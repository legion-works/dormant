//! Pure tray-action planning plus injected platform I/O execution.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use dormant_core::ipc_proto::{BlankRequestMode, IpcRequest, IpcResponse};
use dormant_core::rules::StateSnapshot;
use dormantctl::client;
use tracing::info;

use crate::menu::Action;

/// The side effects required to carry out a tray action.
#[derive(Debug, Clone)]
pub enum DispatchPlan {
    /// Do not perform any action.
    Ignore,
    /// Send one or more IPC requests to the daemon.
    Ipc(Vec<IpcRequest>),
    /// Write the local input code to pull a shared display to this machine.
    SwitchToLocal(String),
    /// Open the daemon web UI on this local port.
    OpenWeb(u16),
    /// Request that the platform tray exits.
    Quit,
}

/// Convert a menu action into an I/O-free execution plan.
#[must_use]
pub fn plan_action(
    action: &Action,
    snapshot: Option<&StateSnapshot>,
    unreachable: bool,
) -> DispatchPlan {
    if unreachable && !matches!(action, Action::OpenWebUi { .. } | Action::Quit) {
        return DispatchPlan::Ignore;
    }

    match action {
        Action::Pause(duration) => DispatchPlan::Ipc(vec![IpcRequest::Pause {
            rule: None,
            duration_s: duration.map(|value| value.as_secs()),
        }]),
        Action::Resume => DispatchPlan::Ipc(vec![IpcRequest::Resume { rule: None }]),
        Action::BlankAll => DispatchPlan::Ipc(snapshot.map_or_else(Vec::new, |state| {
            state
                .displays
                .iter()
                .map(|(id, _)| IpcRequest::Blank {
                    display: id.clone(),
                    // Tray's "Force blank all…" is always Hard — the operator
                    // override.  Issue #124 split the policy: the tray
                    // deliberately stays on the safe-to-invoke path and
                    // confirms the intent through the label, not by deferring
                    // to the safe default.
                    mode: BlankRequestMode::Hard,
                })
                .collect()
        })),
        Action::WakeAll => DispatchPlan::Ipc(snapshot.map_or_else(Vec::new, |state| {
            state
                .displays
                .iter()
                .map(|(id, _)| IpcRequest::Wake {
                    display: id.clone(),
                })
                .collect()
        })),
        Action::BlankOne(display) => {
            if display_in_snapshot(display, snapshot) {
                DispatchPlan::Ipc(vec![IpcRequest::Blank {
                    display: display.clone(),
                    mode: BlankRequestMode::Hard,
                }])
            } else {
                DispatchPlan::Ignore
            }
        }
        Action::WakeOne(display) => {
            if display_in_snapshot(display, snapshot) {
                DispatchPlan::Ipc(vec![IpcRequest::Wake {
                    display: display.clone(),
                }])
            } else {
                DispatchPlan::Ignore
            }
        }
        Action::SwitchToLocal(display) => {
            if display_in_snapshot(display, snapshot) {
                DispatchPlan::SwitchToLocal(display.clone())
            } else {
                DispatchPlan::Ignore
            }
        }
        Action::LockInput(display, code) if display_in_snapshot(display, snapshot) => {
            DispatchPlan::Ipc(vec![IpcRequest::Lock {
                display: display.clone(),
                code: Some(*code),
            }])
        }
        Action::UnlockInput(display) if display_in_snapshot(display, snapshot) => {
            DispatchPlan::Ipc(vec![IpcRequest::Unlock {
                display: display.clone(),
            }])
        }
        Action::OpenWebUi { port } => DispatchPlan::OpenWeb(*port),
        Action::Quit => DispatchPlan::Quit,
        Action::Separator | Action::LockInput(_, _) | Action::UnlockInput(_) => {
            DispatchPlan::Ignore
        }
    }
}

/// A targeted action must not name a display the daemon no longer reports:
/// the tray menu can be stale by the time a human clicks it (reload, hotplug,
/// config change), and a request for a gone display fails against the daemon.
/// A missing snapshot means there is nothing to validate against, matching
/// `BlankAll`'s `None`-means-no-displays treatment.
fn display_in_snapshot(display: &str, snapshot: Option<&StateSnapshot>) -> bool {
    snapshot.is_some_and(|state| state.displays.iter().any(|(id, _)| id == display))
}

/// Platform operations needed by [`execute_plan`].
pub trait DispatchCapabilities: Send + Sync + 'static {
    /// Send one request to the daemon.
    ///
    /// # Errors
    ///
    /// Returns an error if the connection or daemon request fails.
    fn send_ipc(&self, socket: &Path, request: &IpcRequest) -> Result<()>;

    /// Open the local web UI.
    ///
    /// # Errors
    ///
    /// Returns an error if the platform browser opener cannot be started.
    fn open_web(&self, port: u16) -> Result<()>;

    /// Request that the tray exits.
    fn request_quit(&self);
}

/// Concrete capabilities used by the Linux tray frontend.
pub struct SystemCapabilities {
    request_quit: Arc<dyn Fn() + Send + Sync>,
    send_request: Arc<IpcSender>,
    open_url: Arc<UrlOpener>,
}

type IpcSender = dyn Fn(&Path, &IpcRequest) -> Result<IpcResponse> + Send + Sync;
type UrlOpener = dyn Fn(&str) -> Result<()> + Send + Sync;

impl SystemCapabilities {
    /// Create capabilities whose quit operation calls `request_quit`.
    #[must_use]
    pub fn new(request_quit: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self {
            request_quit,
            send_request: Arc::new(client::send_request),
            open_url: Arc::new(open_system_url),
        }
    }
}

impl DispatchCapabilities for SystemCapabilities {
    fn send_ipc(&self, socket: &Path, request: &IpcRequest) -> Result<()> {
        let response = (self.send_request)(socket, request)?;
        if !response.ok {
            anyhow::bail!(
                "daemon returned error: {}",
                response.error.as_deref().unwrap_or("unknown")
            );
        }
        Ok(())
    }

    fn open_web(&self, port: u16) -> Result<()> {
        let url = format!("http://127.0.0.1:{port}");
        (self.open_url)(&url)?;
        info!(%url, "opened web UI");
        Ok(())
    }

    fn request_quit(&self) {
        (self.request_quit)();
    }
}

fn open_system_url(url: &str) -> Result<()> {
    #[cfg(target_os = "linux")]
    let opener = "xdg-open";
    #[cfg(target_os = "macos")]
    let opener = "open";
    std::process::Command::new(opener).arg(url).spawn()?;
    Ok(())
}

/// Execute a plan through the supplied platform capabilities.
///
/// # Errors
///
/// Returns an error when the daemon rejects an IPC request or a platform
/// operation fails.
pub async fn execute_plan(
    plan: DispatchPlan,
    socket: PathBuf,
    capabilities: Arc<dyn DispatchCapabilities>,
) -> Result<()> {
    match plan {
        DispatchPlan::Ignore => Ok(()),
        DispatchPlan::Ipc(requests) => {
            tokio::task::spawn_blocking(move || {
                for request in requests {
                    capabilities.send_ipc(&socket, &request)?;
                }
                Ok::<(), anyhow::Error>(())
            })
            .await??;
            Ok(())
        }
        DispatchPlan::SwitchToLocal(display_id) => {
            let socket_clone = socket.clone();
            let request = IpcRequest::SwitchToLocal {
                display: display_id.clone(),
                // Tray never forces — the operator override is a CLI /
                // web affordance, not a tray action.
                force: false,
            };
            tokio::task::spawn_blocking(move || capabilities.send_ipc(&socket_clone, &request))
                .await??;
            info!(display = %display_id, "switch to local dispatched");
            Ok(())
        }
        DispatchPlan::OpenWeb(port) => capabilities.open_web(port),
        DispatchPlan::Quit => {
            capabilities.request_quit();
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use super::{
        DispatchCapabilities, DispatchPlan, SystemCapabilities, execute_plan, plan_action,
    };
    use crate::menu::Action;
    use dormant_core::ipc_proto::{BlankRequestMode, IpcRequest, IpcResponse};
    use dormant_core::rules::{DisplaySnapshot, StateSnapshot};

    fn display(id: &str) -> (String, DisplaySnapshot) {
        (
            id.into(),
            DisplaySnapshot {
                phase: "active".into(),
                inhibited: false,
                paused: false,
                cmd_gen: 0,
                scope: dormant_core::config::DisplayScope::Private,
                owned: true,
                observed_input_code: None,
                panel_state: None,
                controllers: vec![],
                wake_attempts: 0,
                last_blank_failed: false,
                stage: None,
                rules: vec![],
            },
        )
    }

    fn two_display_snapshot() -> StateSnapshot {
        StateSnapshot {
            sensors: vec![],
            zones: vec![],
            displays: vec![display("a"), display("b")],
            pending_reload: None,
            rollback: None,
            kvm: None,
            wear_sampling_status: None,
        }
    }

    #[test]
    fn blank_all_fans_out_to_snapshot_displays() {
        let DispatchPlan::Ipc(requests) =
            plan_action(&Action::BlankAll, Some(&two_display_snapshot()), false)
        else {
            panic!("expected IPC plan")
        };
        assert_eq!(
            serde_json::to_value(requests).unwrap(),
            serde_json::json!([
                {"req": "blank", "display": "a", "mode": "hard"},
                {"req": "blank", "display": "b", "mode": "hard"}
            ])
        );
    }

    /// `Action::BlankOne` from a single-display snapshot must emit one
    /// explicit-`hard` `Blank` request.  The tray never soft-blanks; the
    /// operator override is the only mode the menu offers (issue #124).
    #[test]
    fn blank_one_emits_explicit_hard_wire_request() {
        let DispatchPlan::Ipc(requests) = plan_action(
            &Action::BlankOne("a".into()),
            Some(&two_display_snapshot()),
            false,
        ) else {
            panic!("expected IPC plan")
        };
        assert_eq!(
            serde_json::to_value(requests).unwrap(),
            serde_json::json!([{"req": "blank", "display": "a", "mode": "hard"}])
        );
    }

    /// A targeted action whose display id is no longer in the snapshot must
    /// not be planned — the tray menu can be stale by the time a human clicks
    /// it (reload, hotplug, config change).  Issue #319.
    #[test]
    fn targeted_action_ignores_display_missing_from_snapshot() {
        let snapshot = two_display_snapshot();
        assert!(matches!(
            plan_action(&Action::BlankOne("gone".into()), Some(&snapshot), false),
            DispatchPlan::Ignore
        ));
        assert!(matches!(
            plan_action(&Action::WakeOne("gone".into()), Some(&snapshot), false),
            DispatchPlan::Ignore
        ));
        assert!(matches!(
            plan_action(
                &Action::SwitchToLocal("gone".into()),
                Some(&snapshot),
                false
            ),
            DispatchPlan::Ignore
        ));

        // Membership is exact: a case-insensitive or prefix/substring match
        // must not resurrect a stale target. Display ids are config-defined
        // identifiers — near-misses name a different display, never the
        // same one.
        for near_miss in ["A", "a-gone"] {
            assert!(
                matches!(
                    plan_action(&Action::BlankOne(near_miss.into()), Some(&snapshot), false),
                    DispatchPlan::Ignore
                ),
                "BlankOne({near_miss}) must be ignored"
            );
            assert!(
                matches!(
                    plan_action(&Action::WakeOne(near_miss.into()), Some(&snapshot), false),
                    DispatchPlan::Ignore
                ),
                "WakeOne({near_miss}) must be ignored"
            );
            assert!(
                matches!(
                    plan_action(
                        &Action::SwitchToLocal(near_miss.into()),
                        Some(&snapshot),
                        false
                    ),
                    DispatchPlan::Ignore
                ),
                "SwitchToLocal({near_miss}) must be ignored"
            );
        }
    }

    /// A targeted action with no snapshot at all is treated like `BlankAll`'s
    /// `None`-means-no-displays rule: there is nothing to validate against, so
    /// the plan is ignored rather than firing a request at a possibly-gone
    /// display.  Issue #319.
    #[test]
    fn targeted_action_ignores_absent_snapshot() {
        assert!(matches!(
            plan_action(&Action::BlankOne("a".into()), None, false),
            DispatchPlan::Ignore
        ));
        assert!(matches!(
            plan_action(&Action::WakeOne("a".into()), None, false),
            DispatchPlan::Ignore
        ));
        assert!(matches!(
            plan_action(&Action::SwitchToLocal("a".into()), None, false),
            DispatchPlan::Ignore
        ));
    }

    #[test]
    fn targeted_actions_reject_a_prefix_of_a_reported_display() {
        let mut snapshot = two_display_snapshot();
        snapshot.displays = vec![display("desk-left"), display("desk-right")];

        for action in [
            Action::BlankOne("desk".into()),
            Action::WakeOne("desk".into()),
            Action::SwitchToLocal("desk".into()),
        ] {
            assert!(
                matches!(
                    plan_action(&action, Some(&snapshot), false),
                    DispatchPlan::Ignore
                ),
                "{action:?} must not match a reported display by prefix"
            );
        }
    }

    #[test]
    fn unreachable_suppresses_mutation_but_not_open_or_quit() {
        assert!(matches!(
            plan_action(&Action::Resume, None, true),
            DispatchPlan::Ignore
        ));
        assert!(matches!(
            plan_action(&Action::OpenWebUi { port: 8137 }, None, true),
            DispatchPlan::OpenWeb(8137)
        ));
        assert!(matches!(
            plan_action(&Action::Quit, None, true),
            DispatchPlan::Quit
        ));
    }

    #[test]
    fn system_ipc_reports_daemon_rejection() {
        let capabilities = SystemCapabilities {
            send_request: Arc::new(|_, _| Ok(IpcResponse::error("display disappeared"))),
            ..SystemCapabilities::new(Arc::new(|| {}))
        };
        let error = capabilities
            .send_ipc(Path::new("unused"), &IpcRequest::Status)
            .expect_err("daemon rejection must not report success");
        assert_eq!(
            error.to_string(),
            "daemon returned error: display disappeared"
        );
    }

    #[test]
    fn system_open_web_requests_loopback_url() {
        let opened = Arc::new(Mutex::new(Vec::new()));
        let urls = Arc::clone(&opened);
        let capabilities = SystemCapabilities {
            open_url: Arc::new(move |url| {
                urls.lock().unwrap().push(url.to_owned());
                Ok(())
            }),
            ..SystemCapabilities::new(Arc::new(|| {}))
        };
        capabilities.open_web(4242).unwrap();
        assert_eq!(
            *opened.lock().unwrap(),
            ["http://127.0.0.1:4242"],
            "Open web UI must invoke the opener with the selected loopback port"
        );
    }

    #[test]
    fn system_request_quit_calls_platform_callback() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let quit = Arc::new(AtomicBool::new(false));
        let called = Arc::clone(&quit);
        let capabilities = SystemCapabilities::new(Arc::new(move || {
            called.store(true, Ordering::Relaxed);
        }));
        capabilities.request_quit();
        assert!(
            quit.load(Ordering::Relaxed),
            "Quit must call the platform callback"
        );
    }

    #[derive(Default)]
    struct MockCapabilities {
        requests: Mutex<Vec<IpcRequest>>,
        ports: Mutex<Vec<u16>>,
        quits: Mutex<usize>,
    }

    impl DispatchCapabilities for MockCapabilities {
        fn send_ipc(&self, _: &Path, request: &IpcRequest) -> anyhow::Result<()> {
            self.requests.lock().unwrap().push(request.clone());
            Ok(())
        }

        fn open_web(&self, port: u16) -> anyhow::Result<()> {
            self.ports.lock().unwrap().push(port);
            Ok(())
        }

        fn request_quit(&self) {
            *self.quits.lock().unwrap() += 1;
        }
    }

    #[tokio::test]
    async fn execute_plan_dispatches_in_order_and_invokes_side_effects_once() {
        let capabilities = Arc::new(MockCapabilities::default());
        let ipc_capabilities = capabilities.clone();
        execute_plan(
            DispatchPlan::Ipc(vec![
                IpcRequest::Blank {
                    display: "a".into(),
                    mode: BlankRequestMode::Hard,
                },
                IpcRequest::Wake {
                    display: "b".into(),
                },
            ]),
            "/tmp/dormant.sock".into(),
            ipc_capabilities,
        )
        .await
        .unwrap();
        execute_plan(
            DispatchPlan::OpenWeb(8137),
            "/tmp/dormant.sock".into(),
            capabilities.clone(),
        )
        .await
        .unwrap();
        execute_plan(
            DispatchPlan::Quit,
            "/tmp/dormant.sock".into(),
            capabilities.clone(),
        )
        .await
        .unwrap();

        assert_eq!(
            serde_json::to_value(capabilities.requests.lock().unwrap().as_slice()).unwrap(),
            serde_json::json!([
                {"req": "blank", "display": "a", "mode": "hard"},
                {"req": "wake", "display": "b"}
            ])
        );
        assert_eq!(*capabilities.ports.lock().unwrap(), vec![8137]);
        assert_eq!(*capabilities.quits.lock().unwrap(), 1);
    }

    #[test]
    fn plan_action_switch_to_local_maps_to_dispatch_plan() {
        let flag = plan_action(
            &Action::SwitchToLocal("a".into()),
            Some(&two_display_snapshot()),
            false,
        );
        assert!(matches!(
            flag,
            DispatchPlan::SwitchToLocal(id) if id == "a"
        ));
    }

    #[test]
    fn switch_to_local_unreachable_is_ignored() {
        assert!(matches!(
            plan_action(&Action::SwitchToLocal("monitor".into()), None, true),
            DispatchPlan::Ignore
        ));
    }

    #[tokio::test]
    async fn execute_switch_to_local_sends_ipc_request() {
        let capabilities = Arc::new(MockCapabilities::default());
        let caps = capabilities.clone();
        execute_plan(
            DispatchPlan::SwitchToLocal("monitor".into()),
            "/tmp/dormant.sock".into(),
            caps,
        )
        .await
        .unwrap();

        let requests = capabilities.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            serde_json::to_value(&requests[0]).unwrap(),
            serde_json::json!({"req": "switch_to_local", "display": "monitor"})
        );
    }
}
