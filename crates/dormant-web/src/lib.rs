//! `dormant-web` — local, loopback-only web dashboard for dormant.
//!
//! # Architecture
//!
//! This crate is an axum HTTP/WS bridge that reads live daemon state from
//! cloned engine channels and serves a dashboard SPA.  It depends on
//! [`dormant_core`] (types, channels, config) and [`dormant_doctor`]
//! (live-owned-state diagnostics) but NOT on `dormantd` — the daemon
//! creates a [`WebState`] from its own handles and calls [`spawn`].
//!
//! # Feature gate
//!
//! The crate is an optional dependency of `dormantd`, gated behind the
//! `web-ui` Cargo feature.  When the feature is off, zero web code is
//! compiled and the daemon binary is byte-identical to M1.

mod assets;
mod config_patch;
mod error;
mod event_ring;
mod routes;
mod security;
mod server;
mod state;
#[cfg(test)]
mod test_support;

use std::net::SocketAddr;

use tokio::task::JoinHandle;

pub use state::{WebState, WebStateInner, WebStateInnerParams};

/// Production daemon IPC transport over the configured Unix socket.
pub(crate) struct SocketDaemonIpc;

impl state::DaemonIpc for SocketDaemonIpc {
    fn request<'a>(
        &'a self,
        socket: std::path::PathBuf,
        request: dormant_core::ipc_proto::IpcRequest,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<dormant_core::ipc_proto::IpcResponse, error::WebError>,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                #[cfg(unix)]
                {
                    use std::io::{BufRead, BufReader, Write};
                    use std::os::unix::net::UnixStream;

                    let mut stream = UnixStream::connect(socket)
                        .map_err(|_| error::WebError::CoordinationUnavailable)?;
                    let line = serde_json::to_string(&request)
                        .map_err(|_| error::WebError::CoordinationUnavailable)?;
                    writeln!(stream, "{line}")
                        .map_err(|_| error::WebError::CoordinationUnavailable)?;
                    stream
                        .flush()
                        .map_err(|_| error::WebError::CoordinationUnavailable)?;
                    let mut line = String::new();
                    BufReader::new(stream)
                        .read_line(&mut line)
                        .map_err(|_| error::WebError::CoordinationUnavailable)?;
                    serde_json::from_str(&line)
                        .map_err(|_| error::WebError::CoordinationUnavailable)
                }
                #[cfg(not(unix))]
                {
                    let _ = (socket, request);
                    Err(error::WebError::CoordinationUnavailable)
                }
            })
            .await
            .map_err(|_| error::WebError::CoordinationUnavailable)?
        })
    }
}

pub(crate) async fn request_daemon_ipc(
    state: &WebState,
    request: dormant_core::ipc_proto::IpcRequest,
) -> Result<dormant_core::ipc_proto::IpcResponse, error::WebError> {
    let socket = dormant_core::paths::resolve_socket_path(
        state.inner.config_rx.borrow().daemon.socket_path.as_deref(),
    );
    state.inner.ipc.request(socket, request).await
}

/// Spawn the web server on `bind`, returning a [`JoinHandle`] for the
/// server task together with the resolved [`SocketAddr`] (useful when
/// `bind` uses port 0 for an ephemeral assignment).
///
/// The resolved address is reported back via a oneshot from inside the
/// spawned task, so the caller receives it after a successful bind (no
/// port-release race).
///
/// # Errors
///
/// Returns [`std::io::Error`] if the spawned task drops before binding
/// or the addr-report oneshot is cancelled.
pub async fn spawn(
    bind: SocketAddr,
    state: WebState,
) -> std::io::Result<(JoinHandle<()>, SocketAddr)> {
    // ── Startup hygiene: prune stale temp files ─────────────────────────────
    // config.toml.tmp.* files older than 1 hour are leftovers from a
    // previous apply that crashed before it could clean up.
    prune_stale_temps(&state.inner.config_path);

    let (addr_tx, addr_rx) = tokio::sync::oneshot::channel();

    let handle = tokio::spawn(async move {
        if let Err(e) = server::serve_and_report(bind, state, addr_tx).await {
            tracing::error!(event = "web_server_exited", error = %e);
        }
    });

    let addr = addr_rx
        .await
        .map_err(|_| std::io::Error::other("web server task dropped before binding"))?;

    tracing::info!(
        event = "web_listening",
        bind = %addr,
        "dormant web UI started"
    );

    Ok((handle, addr))
}

/// Remove `config.toml.tmp.*` files older than 1 hour from the config
/// directory.  These are leftovers from a previous apply that crashed
/// before it could clean up its temp file; they are safe to delete
/// because any apply writing them is long dead.
pub(crate) fn prune_stale_temps(config_path: &std::path::Path) {
    let Some(dir) = config_path.parent() else {
        return;
    };

    let Some(cutoff) =
        std::time::SystemTime::now().checked_sub(std::time::Duration::from_secs(3600))
    else {
        return;
    };

    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };

    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !name_str.starts_with("config.toml.tmp.") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if modified < cutoff {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

// ── Tests ───────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use dormant_core::config::schema::{Config, Credentials, DaemonConfig};
    use dormant_core::rules::{ControlMsg, StateSnapshot};
    use dormant_doctor::DoctorService;
    use indexmap::IndexMap;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::{broadcast, mpsc, watch};
    use tokio_util::sync::CancellationToken;

    /// Build a fake engine that responds to `ControlMsg::Snapshot` with a
    /// canned [`StateSnapshot`].  Spawned as a background task; returns the
    /// sender so the test can inject messages.
    fn spawn_fake_engine(snapshot: StateSnapshot) -> mpsc::Sender<ControlMsg> {
        let (ctl_tx, mut ctl_rx) = mpsc::channel::<ControlMsg>(64);
        tokio::spawn(async move {
            while let Some(msg) = ctl_rx.recv().await {
                if let ControlMsg::Snapshot(tx) = msg {
                    let _ = tx.send(snapshot.clone());
                }
            }
        });
        ctl_tx
    }

    /// Build a minimal [`WebState`] with fake channels for the test.
    /// Only `ctl_tx` and `cancel` carry real data; the other receivers
    /// hold dummy senders that are kept alive for the test's duration.
    fn test_web_state(
        ctl_tx: mpsc::Sender<ControlMsg>,
        bind: SocketAddr,
    ) -> (WebState, CancellationToken) {
        let cancel = CancellationToken::new();

        let (reload_trigger_tx, reload_trigger_rx) =
            mpsc::channel::<dormant_core::reload::ReloadRequest>(8);
        let (reload_tx, reload_rx) = broadcast::channel(16);

        let config = Arc::new(Config {
            coordination: dormant_core::config::CoordinationConfig::default(),
            config_version: 1,
            daemon: DaemonConfig::default(),
            wear: dormant_core::config::schema::WearConfig::default(),
            notifications: dormant_core::config::schema::NotificationsConfig::default(),
            watchdog: dormant_core::config::schema::WatchdogConfig::default(),
            audio: dormant_core::config::schema::AudioConfig::default(),
            sensors: IndexMap::default(),
            zones: IndexMap::default(),
            displays: IndexMap::default(),
            rules: IndexMap::default(),
            keymap: dormant_core::config::KeymapConfig::default(),
            input_filter: dormant_core::config::InputFilterConfig::default(),
            publish: dormant_core::config::PublishConfig::default(),
        });
        let creds = Arc::new(Credentials::default());

        let (config_tx, config_rx) = watch::channel(config);
        let (creds_tx, creds_rx) = watch::channel(creds);

        // Keep senders alive so the receivers don't close.
        std::mem::forget(reload_tx);
        std::mem::forget(config_tx);
        std::mem::forget(creds_tx);
        std::mem::forget(reload_trigger_rx);

        let doctor = DoctorService::new(ctl_tx.clone(), config_rx.clone(), creds_rx.clone());

        let state = WebState::new(WebStateInner::new_for_test(WebStateInnerParams {
            ctl_tx,
            reload_requester: dormant_core::reload::ReloadRequester::new(reload_trigger_tx),
            reload_rx,
            config_rx,
            creds_rx,
            config_path: PathBuf::from("/dev/null"),
            creds_path: PathBuf::from("/dev/null"),
            doctor,
            wear: std::sync::Arc::new(std::sync::RwLock::new(std::collections::HashMap::new())),
            web_bind: bind,
            cancel: cancel.clone(),
            reload_timeout: Duration::from_secs(10),
            wear_sampling_rx: tokio::sync::watch::channel(None).1,
            per_display_statuses_rx: tokio::sync::watch::channel(std::collections::BTreeMap::new())
                .1,
        }));

        (state, cancel)
    }

    /// The critical smoke test: spawn on loopback with an ephemeral port,
    /// GET `/api/state`, receive 200 + the canned snapshot JSON, then
    /// cancel gracefully.
    #[tokio::test]
    async fn spawn_binds_loopback_and_serves_state() {
        let snapshot = StateSnapshot {
            sensors: vec![],
            zones: vec![],
            displays: vec![],
            pending_reload: None,
            rollback: None,
            kvm: None,
            wear_sampling_status: None,
        };

        let ctl_tx = spawn_fake_engine(snapshot.clone());
        let bind: SocketAddr = ([127, 0, 0, 1], 0).into();
        let (state, cancel) = test_web_state(ctl_tx, bind);
        let (handle, addr) = spawn(bind, state)
            .await
            .expect("spawn should bind loopback:0");

        // Build the URL and make the GET request.
        let url = format!("http://{addr}/api/state");
        let client = reqwest::Client::new();
        let resp = client
            .get(&url)
            .send()
            .await
            .expect("GET /api/state should succeed");
        assert_eq!(resp.status(), 200, "expected 200 OK, got {}", resp.status());

        let body: serde_json::Value = resp.json().await.unwrap();
        let expected: serde_json::Value = serde_json::to_value(&snapshot).unwrap();
        assert_eq!(body, expected);

        // Shut down.
        cancel.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(5), handle)
            .await
            .expect("server should shut down within 5s")
            .expect("server task should not panic");
    }

    #[tokio::test]
    async fn spawn_accepts_post_origin_on_ephemeral_port() {
        let bind: SocketAddr = ([127, 0, 0, 1], 0).into();
        let (ctl_tx, mut ctl_rx) = mpsc::channel(1);
        let (state, cancel) = test_web_state(ctl_tx, bind);
        let (handle, addr) = spawn(bind, state).await.unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let url = format!("http://{addr}/api/pause");
        let post = |origin| {
            client
                .post(&url)
                .header("Origin", origin)
                .header("Content-Type", "application/json")
                .body("{}")
        };

        let other_port = if addr.port() == 8080 { 8081 } else { 8080 };
        let wrong_origin = format!("http://127.0.0.1:{other_port}");
        let response = post(wrong_origin).send().await.unwrap();
        assert_eq!(response.status(), 403, "a different port must be rejected");
        assert!(ctl_rx.try_recv().is_err());

        let response = post(format!("http://{addr}")).send().await.unwrap();
        assert_eq!(response.status(), 200, "the bound port must be accepted");
        assert!(ctl_rx.try_recv().is_ok());

        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .unwrap()
            .unwrap();
    }

    /// After cancellation, the server shuts down and the join handle
    /// resolves.
    #[tokio::test]
    async fn spawn_shuts_down_gracefully_on_cancel() {
        let snapshot = StateSnapshot {
            sensors: vec![],
            zones: vec![],
            displays: vec![],
            pending_reload: None,
            rollback: None,
            kvm: None,
            wear_sampling_status: None,
        };

        let ctl_tx = spawn_fake_engine(snapshot);
        let bind: SocketAddr = ([127, 0, 0, 1], 0).into();
        let (state, cancel) = test_web_state(ctl_tx, bind);
        let (handle, _addr) = spawn(bind, state)
            .await
            .expect("spawn should bind loopback:0");

        cancel.cancel();
        // The join handle should resolve promptly (within 5s).
        tokio::time::timeout(std::time::Duration::from_secs(5), handle)
            .await
            .expect("server should shut down within 5s")
            .expect("server task should not panic");
    }
}
