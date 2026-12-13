//! Connector identity and signal state from Linux DRM sysfs.

/// Read the uniquely connected panel on a compositor connector.
#[must_use]
pub fn read(connector: &str) -> Option<String> {
    read_at(std::path::Path::new("/sys/class/drm"), connector)
}

/// Read from an injectable DRM root; unavailable or ambiguous evidence is `None`.
#[must_use]
#[cfg(not(target_os = "linux"))]
pub fn read_at(_root: &std::path::Path, _connector: &str) -> Option<String> {
    None
}

/// Read from an injectable DRM root; unavailable or ambiguous evidence is `None`.
#[must_use]
#[cfg(target_os = "linux")]
pub fn read_at(root: &std::path::Path, connector: &str) -> Option<String> {
    let edid = std::fs::read(connected_at(root, connector)?.join("edid")).ok()?;
    let identity = crate::vcp_ops::parse_edid_identity(&edid)?;
    crate::vcp_ops::VcpDisplayInfo {
        ident_string: String::new(),
        manufacturer: identity.manufacturer,
        model: identity.model,
        serial: identity.serial,
    }
    .claim_identity()
}

/// Read the largest listed mode on a uniquely connected Linux DRM connector.
#[must_use]
pub fn largest_mode(connector: &str) -> Option<(u32, u32)> {
    #[cfg(target_os = "linux")]
    {
        largest_mode_at(std::path::Path::new("/sys/class/drm"), connector)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = connector;
        None
    }
}

#[cfg(target_os = "linux")]
fn largest_mode_at(root: &std::path::Path, connector: &str) -> Option<(u32, u32)> {
    std::fs::read_to_string(connected_at(root, connector)?.join("modes"))
        .ok()?
        .lines()
        .filter_map(|line| {
            let (width, height) = line.trim().split_once('x')?;
            let mode = (width.parse::<u32>().ok()?, height.parse::<u32>().ok()?);
            (mode.0 != 0 && mode.1 != 0).then_some(mode)
        })
        .max_by_key(|&(width, height)| (u64::from(width) * u64::from(height), width, height))
}

#[cfg(target_os = "linux")]
fn signal_active_at(root: &std::path::Path, connector: &str) -> Option<bool> {
    let path = connected_at(root, connector)?;
    let dpms = std::fs::read_to_string(path.join("dpms")).ok();
    let enabled = std::fs::read_to_string(path.join("enabled")).ok();
    match (
        dpms.as_deref().map(str::trim),
        enabled.as_deref().map(str::trim),
    ) {
        (Some("Off"), _) | (_, Some("disabled")) => Some(false),
        (Some("On"), Some("enabled")) => Some(true),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn connected_at(root: &std::path::Path, connector: &str) -> Option<std::path::PathBuf> {
    let mut connected = None;
    for entry in std::fs::read_dir(root).ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(card) = name
            .strip_suffix(connector)
            .and_then(|s| s.strip_suffix('-'))
        else {
            continue;
        };
        if !card
            .strip_prefix("card")
            .is_some_and(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
        {
            continue;
        }
        let path = entry.path();
        if std::fs::read_to_string(path.join("status"))
            .ok()
            .as_deref()
            .map(str::trim)
            != Some("connected")
        {
            continue;
        }
        if connected.replace(path).is_some() {
            return None;
        }
    }
    connected
}

/// Object-safe identity read without blocking the caller's async executor.
pub type IdentityRead<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send + 'a>>;

/// An asynchronous read of the connector signal state: on, off, or unknown.
pub type SignalRead<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Option<bool>> + Send + 'a>>;

/// Injectable async boundary shared by ownership and capture gates.
pub trait ConnectorPanelReader: Send + Sync {
    /// Return the connector's claim identity, or inconclusive evidence.
    fn identity<'a>(&'a self, connector: &'a str) -> IdentityRead<'a>;

    /// Get the local output signal state, if known.
    fn signal_active<'a>(&'a self, _connector: &'a str) -> SignalRead<'a> {
        Box::pin(async { None })
    }
}

/// Production DRM reader; filesystem reads do not block the async executor.
pub struct SystemConnectorPanelReader;

impl ConnectorPanelReader for SystemConnectorPanelReader {
    fn identity<'a>(&'a self, connector: &'a str) -> IdentityRead<'a> {
        Box::pin(async move {
            let connector = connector.to_owned();
            tokio::task::spawn_blocking(move || read(&connector))
                .await
                .ok()
                .flatten()
        })
    }

    #[cfg(target_os = "linux")]
    fn signal_active<'a>(&'a self, connector: &'a str) -> SignalRead<'a> {
        Box::pin(async move {
            let connector = connector.to_owned();
            tokio::task::spawn_blocking(move || {
                signal_active_at(std::path::Path::new("/sys/class/drm"), &connector)
            })
            .await
            .ok()
            .flatten()
        })
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::{largest_mode_at, read_at, signal_active_at};

    fn fixture(root: &std::path::Path, card: &str, status: &str, edid: &[u8]) {
        let path = root.join(format!("{card}-HDMI-A-1"));
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("status"), status).unwrap();
        std::fs::write(path.join("edid"), edid).unwrap();
    }

    #[test]
    fn connected_connector_identity() {
        let root = tempfile::tempdir().unwrap();
        fixture(
            root.path(),
            "card1",
            "connected\n",
            &crate::vcp_ops::tests::ag326uzd_edid(),
        );
        assert_eq!(
            read_at(root.path(), "HDMI-A-1").as_deref(),
            Some("AOC:AG326UZD:XK2R9JA000013")
        );
    }

    #[test]
    fn disconnected_connector_is_unknown() {
        let root = tempfile::tempdir().unwrap();
        fixture(
            root.path(),
            "card1",
            "disconnected\n",
            &crate::vcp_ops::tests::ag326uzd_edid(),
        );
        assert_eq!(read_at(root.path(), "HDMI-A-1"), None);
    }

    #[test]
    fn connector_signal_distinguishes_off_on_and_unknown() {
        let root = tempfile::tempdir().unwrap();
        fixture(root.path(), "card1", "connected\n", &[]);
        let connector = "HDMI-A-1";
        let path = root.path().join("card1-HDMI-A-1");
        assert_eq!(signal_active_at(root.path(), connector), None);
        std::fs::write(path.join("dpms"), "Off\n").unwrap();
        assert_eq!(signal_active_at(root.path(), connector), Some(false));
        std::fs::write(path.join("dpms"), "On\n").unwrap();
        std::fs::write(path.join("enabled"), "disabled\n").unwrap();
        assert_eq!(signal_active_at(root.path(), connector), Some(false));
        std::fs::write(path.join("enabled"), "enabled\n").unwrap();
        assert_eq!(signal_active_at(root.path(), connector), Some(true));
        fixture(root.path(), "card2", "connected\n", &[]);
        assert_eq!(signal_active_at(root.path(), connector), None);
    }

    #[test]
    fn absent_connector_is_unknown() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(read_at(root.path(), "HDMI-A-1"), None);
    }

    #[test]
    fn modes_use_largest_area_and_ignore_invalid_lines() {
        let root = tempfile::tempdir().unwrap();
        fixture(root.path(), "card1", "connected\n", &[]);
        let modes = root.path().join("card1-HDMI-A-1/modes");
        std::fs::write(modes, "1920x1080\ninvalid\n3840x2160\n2560x1440\n0x9999\n").unwrap();
        assert_eq!(largest_mode_at(root.path(), "HDMI-A-1"), Some((3840, 2160)));
        fixture(root.path(), "card2", "connected\n", &[]);
        assert_eq!(largest_mode_at(root.path(), "HDMI-A-1"), None);
    }

    #[test]
    fn short_edid_is_unknown() {
        let root = tempfile::tempdir().unwrap();
        fixture(root.path(), "card1", "connected", &[0; 127]);
        assert_eq!(read_at(root.path(), "HDMI-A-1"), None);
    }

    #[test]
    fn ambiguous_connector_is_unknown() {
        let root = tempfile::tempdir().unwrap();
        for card in ["card1", "card2"] {
            fixture(
                root.path(),
                card,
                "connected",
                &crate::vcp_ops::tests::ag326uzd_edid(),
            );
        }
        assert_eq!(read_at(root.path(), "HDMI-A-1"), None);
    }
}
