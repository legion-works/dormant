//! `dormant-doctor` — hardware/connectivity health checks.
//!
//! Probes configured sensors, displays, and credentials to diagnose
//! connectivity and capability issues.  Used by `dormantctl doctor` (offline
//! CLI) and by `dormantd` (online, live-owned-state via `DoctorService`).
//!
//! Wire types (`DoctorReport`, `Check`, `CheckStatus`) are defined in
//! `dormant_core::doctor` so they are reachable from every crate without a
//! cycle.  This crate re-exports them and owns the probe logic.

mod draft;
mod probes;
mod service;
mod types;

pub use dormant_core::doctor::{Check, CheckStatus, DoctorReport};
pub use draft::{
    ConsentSecrets, DisplayInventoryEntry, DraftContext, EnvInfo, SecretSet,
    build_display_inventory, collect_env, format_date_ymd, render_bug_draft, render_feature_draft,
};
pub use service::DoctorService;
pub use types::{ProbeResult, ProbeStatus};

// Re-export probe functions the CLI dispatches per-subcommand.
pub use probes::config::probe_config_inner;
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
pub use probes::ddcci::probe_ddcci;
pub use probes::ha::probe_ha_all;
pub use probes::input_filter::probe_input_filter;
#[cfg(target_os = "macos")]
pub use probes::macos_display_catalog::probe_macos_display_catalog;
#[cfg(target_os = "macos")]
pub use probes::macos_display_sleep::probe_macos_display_sleep;
#[cfg(target_os = "macos")]
pub use probes::macos_idle::probe_macos_idle;
#[cfg(target_os = "macos")]
pub use probes::macos_power::probe_macos_power;
#[cfg(target_os = "macos")]
pub use probes::macos_power_off::probe_macos_power_off_hazard;
pub use probes::mqtt::probe_mqtt_all;
pub use probes::samsung::probe_samsung;
pub use probes::usb::probe_usb;
#[cfg(target_os = "windows")]
pub use probes::windows_idle::probe_windows_idle;

use dormant_core::config::Config;
use dormant_core::config::schema::Credentials;

// ── Boundary mapper ──────────────────────────────────────────────────────────────

/// Map internal probe results into a `DoctorReport`.
///
/// Pass → `Ok`, Fail → `Fail`, Skip → `Skip`,
/// `NotSupported` → `NotSupported`.
#[must_use]
pub fn to_report(results: &[ProbeResult]) -> DoctorReport {
    DoctorReport {
        checks: results
            .iter()
            .map(|r| Check {
                name: r.name.clone(),
                status: match r.status {
                    ProbeStatus::Pass => CheckStatus::Ok,
                    ProbeStatus::Fail => CheckStatus::Fail,
                    ProbeStatus::Skip => CheckStatus::Skip,
                    ProbeStatus::NotSupported => CheckStatus::NotSupported,
                },
                detail: if r.detail.is_empty() {
                    None
                } else {
                    Some(r.detail.clone())
                },
                category: r.category.clone(),
                subject: r.subject.clone(),
            })
            .collect(),
    }
}

// ── Bare-doctor orchestration (single source of truth) ───────────────────────────

/// Run all applicable offline probes against the given config and credentials.
///
/// This is the "bare `dormantctl doctor`" path: validate config first, then
/// probe every sensor + DDC/CI display in parallel.  The CLI calls this and
/// renders the returned results; the daemon path chains [`to_report`] for a
/// `DoctorReport`.
#[allow(clippy::too_many_lines)]
pub async fn probe_all_offline(cfg: &Config, creds: &Credentials) -> Vec<ProbeResult> {
    let mut results = Vec::new();

    // Config probe first.
    let config_result = probes::config::probe_config_inner(cfg, creds).with_category("config");
    let config_ok = config_result.status != ProbeStatus::Fail;
    results.push(config_result);

    // Collect sensor probes.
    let mut sensor_futs: Vec<std::pin::Pin<Box<dyn futures_util::Future<Output = ProbeResult>>>> =
        Vec::new();
    for (id, sensor_cfg) in &cfg.sensors {
        if !config_ok {
            // Skip dependent probes when config is invalid.
            let name = match sensor_cfg {
                dormant_core::config::schema::SensorConfig::Mqtt(_) => format!("mqtt {id}"),
                dormant_core::config::schema::SensorConfig::Ha(_) => format!("ha {id}"),
                dormant_core::config::schema::SensorConfig::UsbLd2410(usb_cfg) => {
                    format!("usb {}", usb_cfg.port)
                }
            };
            results.push(
                ProbeResult::skip(name, "config invalid — fix config first")
                    .with_category("sensor")
                    .with_subject(id.clone()),
            );
            continue;
        }
        match sensor_cfg {
            dormant_core::config::schema::SensorConfig::Mqtt(mqtt_cfg) => {
                let id = id.clone();
                let cfg = mqtt_cfg.clone();
                let creds = creds.clone();
                sensor_futs.push(Box::pin(async move {
                    probes::mqtt::probe_mqtt_one(&id, &cfg, &creds)
                        .await
                        .with_category("sensor")
                        .with_subject(id)
                }));
            }
            dormant_core::config::schema::SensorConfig::Ha(ha_cfg) => {
                let id = id.clone();
                let cfg = ha_cfg.clone();
                let creds = creds.clone();
                sensor_futs.push(Box::pin(async move {
                    probes::ha::probe_ha_one(&id, &cfg, &creds)
                        .await
                        .with_category("sensor")
                        .with_subject(id)
                }));
            }
            dormant_core::config::schema::SensorConfig::UsbLd2410(usb_cfg) => {
                let port = usb_cfg.port.clone();
                let baud = usb_cfg.baud;
                sensor_futs.push(Box::pin(async move {
                    probes::usb::probe_usb(&port, baud)
                        .await
                        .with_category("sensor")
                        .with_subject(port)
                }));
            }
        }
    }

    // Run sensor probes in parallel.
    if !sensor_futs.is_empty() {
        let sensor_results = futures_util::future::join_all(sensor_futs).await;
        results.extend(sensor_results);
    }

    // DDC/CI probe if any display uses ddcci (serial after sensors).
    if config_ok {
        let has_ddcci = has_ddcci_display(cfg);
        if has_ddcci {
            #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
            {
                results.push(probes::ddcci::probe_ddcci().await.with_category("display"));
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
            {
                results.push(
                    ProbeResult::not_supported(
                        "ddcci",
                        "DDC/CI is only supported on Linux, macOS, and Windows in this release",
                    )
                    .with_category("display"),
                );
            }
        }
    }

    // macOS-only read-only platform probes — always run on a macOS host
    // (not gated by any per-display/per-sensor config, unlike DDC/CI
    // above): idle-clock health, display-sleep API availability + current
    // per-display state, and active power assertions. All three are
    // read-only diagnostics; none of them ever blanks or wakes a display —
    // that stays exclusively under `doctor exercise <display>`.
    #[cfg(target_os = "macos")]
    {
        results.push(
            probes::macos_idle::probe_macos_idle()
                .await
                .with_category("platform"),
        );
        results.push(
            probes::macos_display_catalog::probe_macos_display_catalog().with_category("platform"),
        );
        results.push(
            probes::macos_display_sleep::probe_macos_display_sleep()
                .await
                .with_category("platform"),
        );
        results.push(
            probes::macos_power::probe_macos_power()
                .await
                .with_category("platform"),
        );
        // Shared-DDC/CI power-off hazard (issue #126): one Fail per
        // hazardous display, with the display id as subject so the
        // operator can map back to a specific [displays.<id>] block.
        results.extend(
            probes::macos_power_off::probe_macos_power_off_hazard(cfg)
                .into_iter()
                .map(|r| r.with_category("platform")),
        );
    }

    // Windows-only read-only platform probe — always run on a Windows host
    // (not gated by any per-display/per-sensor config): idle-clock health.
    // Read-only; never blanks or wakes a display.
    #[cfg(target_os = "windows")]
    {
        results.push(
            probes::windows_idle::probe_windows_idle()
                .await
                .with_category("platform"),
        );
    }

    results
}

fn has_ddcci_display(cfg: &Config) -> bool {
    cfg.displays
        .values()
        .any(|d| d.controllers.iter().any(|c| c == "ddcci"))
}

// ── Tests ───────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_ddcci_is_selected_by_the_controller_name() {
        let mut cfg: Config = serde_json::from_value(serde_json::json!({
            "config_version": 1,
            "displays": {"desk": {"controllers": ["command"]}},
        }))
        .unwrap();
        assert!(
            !has_ddcci_display(&cfg),
            "a non-DDC display must not trigger DDC"
        );
        cfg.displays["desk"].controllers.push("ddcci".into());
        assert!(has_ddcci_display(&cfg), "DDC may be a fallback controller");
    }

    // ── ProbeResult construction ────────────────────────────────────────────

    #[test]
    fn probe_result_pass() {
        let r = ProbeResult::pass("ddcci", "2 displays found");
        assert_eq!(r.name, "ddcci");
        assert_eq!(r.status, ProbeStatus::Pass);
        assert_eq!(r.detail, "2 displays found");
    }

    #[test]
    fn probe_result_fail() {
        let r = ProbeResult::fail("usb /dev/ttyUSB0", "port not found");
        assert_eq!(r.status, ProbeStatus::Fail);
    }

    #[test]
    fn probe_result_skip() {
        let r = ProbeResult::skip("mqtt", "no MQTT sensors");
        assert_eq!(r.status, ProbeStatus::Skip);
    }

    #[test]
    fn probe_result_not_supported() {
        let r = ProbeResult::not_supported("ddcci", "only on Linux");
        assert_eq!(r.status, ProbeStatus::NotSupported);
    }

    // ── to_report mapper ───────────────────────────────────────────────────

    #[test]
    fn to_report_maps_pass_to_ok() {
        let results = [ProbeResult::pass("a", "good")];
        let report = to_report(&results);
        assert_eq!(report.checks.len(), 1);
        assert_eq!(report.checks[0].status, CheckStatus::Ok);
        assert_eq!(report.checks[0].detail.as_deref(), Some("good"));
    }

    #[test]
    fn to_report_maps_fail_to_fail() {
        let results = [ProbeResult::fail("a", "bad")];
        let report = to_report(&results);
        assert_eq!(report.checks[0].status, CheckStatus::Fail);
    }

    #[test]
    fn to_report_maps_skip_to_skip() {
        let results = [ProbeResult::skip("a", "n/a")];
        let report = to_report(&results);
        assert_eq!(report.checks[0].status, CheckStatus::Skip);
    }

    #[test]
    fn to_report_maps_not_supported() {
        let results = [ProbeResult::not_supported("a", "only on Linux")];
        let report = to_report(&results);
        assert_eq!(report.checks[0].status, CheckStatus::NotSupported);
        assert_eq!(report.checks[0].detail.as_deref(), Some("only on Linux"));
    }

    #[test]
    fn to_report_empty_detail_becomes_none() {
        let results = [ProbeResult::pass("a", "")];
        let report = to_report(&results);
        assert_eq!(report.checks[0].detail, None);
    }

    #[test]
    fn to_report_not_supported_serializes_snake_case() {
        let report = to_report(&[ProbeResult::not_supported("ddcci", "only Linux")]);
        let json = serde_json::to_string(&report).unwrap();
        assert!(
            json.contains("not_supported"),
            "expected snake_case 'not_supported': {json}"
        );
        assert!(
            json.contains("only Linux"),
            "detail should be included: {json}"
        );
    }

    #[tokio::test]
    async fn offline_report_probes_sensors_only_after_config_passes() {
        let mut cfg: Config = serde_json::from_value(serde_json::json!({
            "config_version": 1,
            "sensors": {"motion": {"type": "ha", "url": "ws://127.0.0.1:0", "entity": "binary_sensor.motion"}},
        }))
        .unwrap();
        let results = probe_all_offline(&cfg, &Credentials::default()).await;
        assert_eq!(
            results.first().map(|result| result.status),
            Some(ProbeStatus::Fail),
            "an HA sensor without ha_token must fail config"
        );
        assert_eq!(
            results.get(1),
            Some(
                &ProbeResult::skip("ha motion", "config invalid — fix config first")
                    .with_category("sensor")
                    .with_subject("motion")
            ),
            "a missing ha_token must skip the configured sensor"
        );

        let creds = Credentials {
            ha_token: Some("token".into()),
            ..Credentials::default()
        };
        let results = probe_all_offline(&cfg, &creds).await;
        assert_eq!(
            results.first().map(|result| result.status),
            Some(ProbeStatus::Pass),
            "the first check must report a valid configuration"
        );
        let probe = results
            .get(1)
            .expect("a valid configuration must report the configured HA probe");
        assert_eq!(
            (probe.name.as_str(), probe.subject.as_deref()),
            ("ha motion", Some("motion")),
            "a valid configuration must report the configured HA probe"
        );
        assert_ne!(
            probe.detail, "config invalid — fix config first",
            "a valid configuration must run the HA probe"
        );

        let dormant_core::config::schema::SensorConfig::Ha(sensor) = &mut cfg.sensors["motion"]
        else {
            unreachable!();
        };
        sensor.hold_time = Some(std::time::Duration::from_secs(2));
        sensor.stale_timeout = Some(std::time::Duration::from_secs(1));
        let results = probe_all_offline(&cfg, &creds).await;
        assert_eq!(
            results[0].status,
            ProbeStatus::Fail,
            "invalid timings must fail config"
        );
        assert_eq!(
            results.get(1),
            Some(
                &ProbeResult::skip("ha motion", "config invalid — fix config first")
                    .with_category("sensor")
                    .with_subject("motion")
            ),
            "an invalid configuration must skip the configured sensor"
        );
    }
}
