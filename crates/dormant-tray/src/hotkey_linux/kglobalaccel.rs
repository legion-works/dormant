//! Direct KDE `KGlobalAccel` registration.

use async_trait::async_trait;
use futures_util::StreamExt;
use tokio::sync::{mpsc::UnboundedSender, oneshot};
use tracing::{debug, warn};
use zbus::zvariant::OwnedObjectPath;

use super::{accelerator_tokens, switch_to_local_action};
use crate::hotkey::{Accelerator, HotkeyError, HotkeyRegistrar};
use crate::menu::Action;

const SERVICE: &str = "org.kde.kglobalaccel";
const PATH: &str = "/kglobalaccel";
const INTERFACE: &str = "org.kde.KGlobalAccel";
const COMPONENT_INTERFACE: &str = "org.kde.kglobalaccel.Component";
const COMPONENT: &str = "dormant-tray";
const ACTION: &str = "_k_session:claim_panel";
const SET_PRESENT_NO_AUTOLOAD: u32 = 6;

pub(super) struct KGlobalAccelHotkeyRegistrar {
    conn: Option<zbus::Connection>,
    action: Option<(String, String)>,
    signal_task: Option<tokio::task::JoinHandle<()>>,
}

impl KGlobalAccelHotkeyRegistrar {
    pub(super) const fn new() -> Self {
        Self {
            conn: None,
            action: None,
            signal_task: None,
        }
    }
}

fn accelerator_code(accelerator: &Accelerator) -> Result<i32, HotkeyError> {
    let (modifiers, key) = accelerator_tokens(accelerator)?;
    let modifier_bits = modifiers.iter().fold(0_u32, |bits, modifier| {
        bits | match *modifier {
            "Shift" => 0x0200_0000,
            "Control" => 0x0400_0000,
            "Alt" => 0x0800_0000,
            "Meta" | "Super" => 0x1000_0000,
            _ => 0,
        }
    });
    let key_code =
        key_code(key).ok_or_else(|| HotkeyError::InvalidAccelerator(accelerator.raw.clone()))?;
    i32::try_from(modifier_bits | key_code)
        .map_err(|_| HotkeyError::InvalidAccelerator(accelerator.raw.clone()))
}

fn key_code(key: &str) -> Option<u32> {
    if let Some(number) = key.strip_prefix('F').and_then(|n| n.parse::<u32>().ok())
        && (1..=35).contains(&number)
    {
        return Some(0x0100_0030 + number - 1);
    }
    if key.len() == 1 {
        let byte = key.as_bytes()[0];
        return match byte {
            b'a'..=b'z' => Some(u32::from(byte.to_ascii_uppercase())),
            b'A'..=b'Z' | b'0'..=b'9' | b'-' => Some(u32::from(byte)),
            _ => None,
        };
    }
    match key {
        "Space" => Some(0x20),
        "Escape" => Some(0x0100_0000),
        "Tab" => Some(0x0100_0001),
        "Backspace" => Some(0x0100_0003),
        "Return" => Some(0x0100_0004),
        "Enter" => Some(0x0100_0005),
        "Insert" => Some(0x0100_0006),
        "Delete" => Some(0x0100_0007),
        "Home" => Some(0x0100_0010),
        "End" => Some(0x0100_0011),
        "Left" => Some(0x0100_0012),
        "Up" => Some(0x0100_0013),
        "Right" => Some(0x0100_0014),
        "Down" => Some(0x0100_0015),
        "PageUp" => Some(0x0100_0016),
        "PageDown" => Some(0x0100_0017),
        _ => None,
    }
}

fn action_id() -> Vec<String> {
    vec![
        COMPONENT.to_string(),
        ACTION.to_string(),
        "dormant".to_string(),
        "Claim panel".to_string(),
    ]
}

async fn unregister_action(
    conn: &zbus::Connection,
    component: &str,
    action: &str,
) -> Result<(), HotkeyError> {
    let proxy = zbus::Proxy::new(conn, SERVICE, PATH, INTERFACE)
        .await
        .map_err(|error| HotkeyError::DbusError(format!("KGlobalAccel proxy: {error}")))?;
    let _removed: bool = proxy
        .call("unregister", &(component, action))
        .await
        .map_err(|error| HotkeyError::DbusError(format!("KGlobalAccel unregister: {error}")))?;
    Ok(())
}

#[async_trait]
impl HotkeyRegistrar for KGlobalAccelHotkeyRegistrar {
    async fn register_claim(
        &mut self,
        accelerator: &Accelerator,
        target: &str,
        tx: UnboundedSender<Action>,
    ) -> Result<(), HotkeyError> {
        self.unregister_claim().await;
        let key = accelerator_code(accelerator)?;
        let conn = zbus::Connection::session()
            .await
            .map_err(|error| HotkeyError::DbusError(format!("session bus: {error}")))?;
        let proxy = zbus::Proxy::new(&conn, SERVICE, PATH, INTERFACE)
            .await
            .map_err(|error| HotkeyError::DbusError(format!("KGlobalAccel proxy: {error}")))?;
        let action_id = action_id();
        let registered: Result<(), HotkeyError> = async {
            let (): () = proxy
                .call("doRegister", &(action_id.clone(),))
                .await
                .map_err(|error| {
                    HotkeyError::DbusError(format!("KGlobalAccel doRegister: {error}"))
                })?;
            let component_path: OwnedObjectPath = proxy
                .call("getComponent", &(COMPONENT,))
                .await
                .map_err(|error| {
                HotkeyError::DbusError(format!("KGlobalAccel getComponent: {error}"))
            })?;
            let (ready_tx, ready_rx) = oneshot::channel();
            let listener_conn = conn.clone();
            let listener_target = target.to_string();
            let signal_task = tokio::spawn(async move {
                if let Err(error) = listen_for_activation(
                    listener_conn,
                    component_path,
                    &listener_target,
                    tx,
                    ready_tx,
                )
                .await
                {
                    warn!(error = %error, "KGlobalAccel activation listener exited");
                }
            });
            ready_rx.await.map_err(|_| {
                HotkeyError::DbusError("KGlobalAccel listener exited during setup".into())
            })??;

            let accepted: Vec<i32> = proxy
                .call(
                    "setShortcut",
                    &(action_id.clone(), vec![key], SET_PRESENT_NO_AUTOLOAD),
                )
                .await
                .map_err(|error| {
                    HotkeyError::DbusError(format!("KGlobalAccel setShortcut: {error}"))
                })?;
            if accepted != vec![key] {
                signal_task.abort();
                return Err(HotkeyError::DbusError(format!(
                    "KGlobalAccel rejected accelerator {accelerator}"
                )));
            }
            self.signal_task = Some(signal_task);
            Ok(())
        }
        .await;

        if let Err(error) = registered {
            let _ = unregister_action(&conn, COMPONENT, ACTION).await;
            return Err(error);
        }
        self.conn = Some(conn);
        self.action = Some((COMPONENT.into(), ACTION.into()));
        debug!(%accelerator, "claim shortcut registered through KGlobalAccel");
        Ok(())
    }

    async fn unregister_claim(&mut self) {
        if let Some(task) = self.signal_task.take() {
            task.abort();
        }
        if let (Some(conn), Some((component, action))) = (&self.conn, self.action.take())
            && let Err(error) = unregister_action(conn, &component, &action).await
        {
            warn!(error = %error, "failed to unregister KGlobalAccel shortcut");
        }
        self.conn = None;
    }
}

async fn listen_for_activation(
    conn: zbus::Connection,
    component_path: OwnedObjectPath,
    target: &str,
    tx: UnboundedSender<Action>,
    ready: oneshot::Sender<Result<(), HotkeyError>>,
) -> Result<(), HotkeyError> {
    let proxy = match zbus::Proxy::new(&conn, SERVICE, component_path, COMPONENT_INTERFACE).await {
        Ok(proxy) => proxy,
        Err(error) => {
            let message = HotkeyError::DbusError(format!("KGlobalAccel component proxy: {error}"));
            let _ = ready.send(Err(message.clone()));
            return Err(message);
        }
    };
    let mut stream = match proxy.receive_signal("globalShortcutPressed").await {
        Ok(stream) => stream,
        Err(error) => {
            let message = HotkeyError::DbusError(format!("KGlobalAccel signal subscribe: {error}"));
            let _ = ready.send(Err(message.clone()));
            return Err(message);
        }
    };
    let _ = ready.send(Ok(()));

    while let Some(signal) = stream.next().await {
        let Ok((component, action, _timestamp)) =
            signal.body().deserialize::<(String, String, i64)>()
        else {
            continue;
        };
        if component != COMPONENT || action != ACTION {
            continue;
        }
        if tx.send(switch_to_local_action(target)).is_err() {
            break;
        }
        debug!(%target, "switch hotkey activated through KGlobalAccel");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accelerator_conversion_matches_qt_wire_format() {
        assert_eq!(
            accelerator_code(&Accelerator::parse("Meta+F12").unwrap()).unwrap(),
            0x1100_003b
        );
        assert_eq!(
            accelerator_code(&Accelerator::parse("Control+Alt+Space").unwrap()).unwrap(),
            0x0c00_0020
        );
    }

    #[test]
    fn accelerator_named_keys_and_modifier_aliases_use_qt_codes() {
        for (configured, expected) in [
            ("Meta+Super+Shift+A", 0x1200_0041),
            ("Shift+a", 0x0200_0041),
            ("Shift+0", 0x0200_0030),
            ("Shift+-", 0x0200_002d),
            ("F1", 0x0100_0030),
            ("F35", 0x0100_0052),
            ("Escape", 0x0100_0000),
            ("Tab", 0x0100_0001),
            ("Backspace", 0x0100_0003),
            ("Return", 0x0100_0004),
            ("Enter", 0x0100_0005),
            ("Insert", 0x0100_0006),
            ("Delete", 0x0100_0007),
            ("Home", 0x0100_0010),
            ("End", 0x0100_0011),
            ("Left", 0x0100_0012),
            ("Up", 0x0100_0013),
            ("Right", 0x0100_0014),
            ("Down", 0x0100_0015),
            ("PageUp", 0x0100_0016),
            ("PageDown", 0x0100_0017),
        ] {
            let accelerator = Accelerator::parse(configured).unwrap();
            assert_eq!(
                accelerator_code(&accelerator).ok(),
                Some(expected),
                "Qt must receive the key and modifier code for {configured}"
            );
        }
    }

    #[test]
    fn claim_action_has_the_kglobalaccel_wire_identity() {
        assert_eq!(
            action_id(),
            [
                "dormant-tray",
                "_k_session:claim_panel",
                "dormant",
                "Claim panel"
            ],
            "KGlobalAccel must receive the stable component and action IDs before their labels"
        );
    }

    #[test]
    fn drop_without_registration_does_not_panic() {
        drop(KGlobalAccelHotkeyRegistrar::new());
    }

    struct UnregisterEndpoint(std::sync::Mutex<Vec<(String, String)>>);

    #[zbus::interface(name = "org.kde.KGlobalAccel")]
    impl UnregisterEndpoint {
        #[zbus(name = "unregister")]
        fn unregister(&self, component: String, action: String) -> bool {
            self.0.lock().unwrap().push((component, action));
            true
        }
    }

    #[tokio::test]
    async fn unregistration_releases_the_claim_on_kglobalaccel() {
        use std::time::Duration;
        use tokio::net::UnixStream;
        use zbus::connection::Builder;

        let (server, client) = UnixStream::pair().unwrap();
        let server = Builder::unix_stream(server)
            .server(zbus::Guid::generate())
            .unwrap()
            .p2p()
            .serve_at(
                "/kglobalaccel",
                UnregisterEndpoint(std::sync::Mutex::default()),
            )
            .unwrap();
        let client = Builder::unix_stream(client).p2p();
        let (server, client) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::try_join!(server.build(), client.build())
        })
        .await
        .expect("start the isolated KGlobalAccel peer")
        .unwrap();
        let mut registrar = KGlobalAccelHotkeyRegistrar {
            conn: Some(client),
            action: Some(("test-component".into(), "test-claim".into())),
            signal_task: None,
        };

        tokio::time::timeout(Duration::from_secs(2), registrar.unregister_claim())
            .await
            .expect("the KGlobalAccel peer must reply to unregister");

        let endpoint = server
            .object_server()
            .interface::<_, UnregisterEndpoint>("/kglobalaccel")
            .await
            .unwrap();
        assert_eq!(
            *endpoint.get().await.0.lock().unwrap(),
            [(String::from("test-component"), String::from("test-claim"))],
            "unregister must send the registered component and action to KGlobalAccel"
        );
        assert!(registrar.action.is_none() && registrar.conn.is_none());
    }

    struct NameOwnerEndpoint {
        client: &'static str,
        owner: zbus::names::OwnedUniqueName,
        matches: std::sync::Mutex<std::collections::HashSet<String>>,
    }

    impl NameOwnerEndpoint {
        fn new() -> Self {
            Self {
                client: ":1.41",
                owner: ":1.42".try_into().unwrap(),
                matches: std::sync::Mutex::default(),
            }
        }
    }

    #[zbus::interface(name = "org.freedesktop.DBus")]
    impl NameOwnerEndpoint {
        fn hello(&self) -> &'static str {
            self.client
        }

        fn get_name_owner(&self, name: &str) -> zbus::names::OwnedUniqueName {
            assert_eq!(name, "org.kde.kglobalaccel");
            self.owner.clone()
        }

        fn add_match(&self, rule: &str) {
            self.matches.lock().unwrap().insert(rule.into());
        }

        fn remove_match(&self, rule: &str) {
            self.matches.lock().unwrap().remove(rule);
        }
    }

    #[tokio::test]
    async fn activation_accepts_only_the_registered_component_and_action() {
        use std::time::Duration;
        use tokio::net::UnixStream;
        use zbus::connection::Builder;

        let deadline = Duration::from_secs(2);
        let (server, client) = UnixStream::pair().unwrap();
        let server = Builder::unix_stream(server)
            .server(zbus::Guid::generate())
            .unwrap()
            .p2p()
            .serve_at("/org/freedesktop/DBus", NameOwnerEndpoint::new())
            .unwrap();
        let client = Builder::unix_stream(client).p2p();
        let (server, client) = tokio::time::timeout(deadline, async {
            tokio::try_join!(server.build(), client.build())
        })
        .await
        .expect("start the isolated KGlobalAccel signal peer")
        .unwrap();

        let path = "/component/dormant_tray";
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (ready_tx, ready_rx) = oneshot::channel();
        let listener = tokio::spawn(listen_for_activation(
            client,
            path.try_into().unwrap(),
            "display",
            tx,
            ready_tx,
        ));
        let ready = tokio::time::timeout(deadline, ready_rx).await;
        assert!(
            matches!(ready, Ok(Ok(Ok(())))),
            "the KGlobalAccel activation listener must subscribe before reporting ready: {ready:?}"
        );

        for (component, action) in [
            ("other-component-1", ACTION),
            ("other-component-2", ACTION),
            (COMPONENT, "other-action-1"),
            (COMPONENT, "other-action-2"),
            (COMPONENT, ACTION),
        ] {
            let message = zbus::Message::signal(path, COMPONENT_INTERFACE, "globalShortcutPressed")
                .unwrap()
                .sender(":1.42")
                .unwrap()
                .build(&(component, action, 0_i64))
                .unwrap();
            server.send(&message).await.unwrap();
        }
        server.close().await.unwrap();
        tokio::time::timeout(deadline, listener)
            .await
            .expect("the listener must stop when the peer closes")
            .unwrap()
            .unwrap();

        let actions: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert_eq!(
            actions,
            [Action::SwitchToLocal("display".into())],
            "only the registered component and action may dispatch a switch"
        );
    }

    #[derive(Default)]
    struct RejectShortcutEndpoint(std::sync::Mutex<Option<Vec<String>>>);

    #[zbus::interface(name = "org.kde.KGlobalAccel")]
    impl RejectShortcutEndpoint {
        #[zbus(name = "doRegister")]
        fn do_register(&self, action: Vec<String>) {
            *self.0.lock().unwrap() = Some(action);
        }

        #[zbus(name = "getComponent")]
        fn get_component(&self, component: &str) -> OwnedObjectPath {
            assert_eq!(component, "dormant-tray");
            assert!(self.0.lock().unwrap().is_some());
            "/component/dormant_tray".try_into().unwrap()
        }

        #[zbus(name = "setShortcut")]
        fn set_shortcut(&self, action: Vec<String>, keys: Vec<i32>, mode: u32) -> Vec<i32> {
            assert_eq!(*self.0.lock().unwrap(), Some(action));
            assert!(keys.into_iter().eq([0x1100_003b]));
            assert_eq!(mode, 6);
            Vec::new()
        }

        #[zbus(name = "unregister")]
        fn unregister(&self, component: &str, action: &str) -> bool {
            self.0
                .lock()
                .unwrap()
                .take()
                .is_some_and(|id| id[0] == component && id[1] == action)
        }
    }

    #[tokio::test]
    async fn registration_reports_a_shortcut_not_granted_by_kglobalaccel() {
        use std::{process::Stdio, time::Duration};
        use tokio::{net::UnixListener, process::Command, time::timeout};
        use zbus::connection::Builder;

        const CHILD: &str = "DORMANT_TRAY_KDE_REJECT_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let accelerator = Accelerator::parse("Meta+F12").unwrap();
            let mut registrar = KGlobalAccelHotkeyRegistrar::new();
            let result = registrar.register_claim(&accelerator, "display", tx).await;
            assert!(
                matches!(&result, Err(HotkeyError::DbusError(detail))
                    if detail == "KGlobalAccel rejected accelerator Meta+F12"),
                "registration must fail when KGlobalAccel grants no shortcut, got {result:?}"
            );
            return;
        }

        let deadline = Duration::from_secs(3);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test-bus.sock");
        let socket = UnixListener::bind(&path).unwrap();
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "hotkey_linux::kglobalaccel::tests::registration_reports_a_shortcut_not_granted_by_kglobalaccel",
            ])
            .env(CHILD, "1")
            .env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}", path.display()))
            .kill_on_drop(true)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("isolate the test bus address in a child process");
        let (stream, _) = timeout(deadline, socket.accept())
            .await
            .expect("registration must connect to the test bus")
            .unwrap();
        let server = Builder::unix_stream(stream)
            .server(zbus::Guid::generate())
            .unwrap()
            .p2p()
            .serve_at("/org/freedesktop/DBus", NameOwnerEndpoint::new())
            .unwrap()
            .serve_at("/kglobalaccel", RejectShortcutEndpoint::default())
            .unwrap();
        let _server = timeout(deadline, server.build())
            .await
            .expect("start the isolated KGlobalAccel peer")
            .unwrap();
        let result = timeout(deadline, child.wait_with_output())
            .await
            .expect("registration with the KGlobalAccel peer must finish")
            .unwrap();
        assert!(
            result.status.success(),
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
    }
}
