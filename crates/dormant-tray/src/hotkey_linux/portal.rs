//! XDG `GlobalShortcuts` portal fallback.

use std::collections::HashMap;

use async_trait::async_trait;
use futures_util::StreamExt;
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, warn};
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

use super::{accelerator_tokens, switch_to_local_action};
use crate::hotkey::{Accelerator, HotkeyError, HotkeyRegistrar};
use crate::menu::Action;

const SERVICE: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const INTERFACE: &str = "org.freedesktop.portal.GlobalShortcuts";
const REQUEST_INTERFACE: &str = "org.freedesktop.portal.Request";
const SESSION_INTERFACE: &str = "org.freedesktop.portal.Session";
const SESSION_CLOSE_METHOD: &str = "Close";

#[async_trait]
trait PortalSessionCloser: Send + Sync {
    async fn close_session(&self, conn: Option<&zbus::Connection>, session: OwnedObjectPath);
}

pub(super) struct ZbusPortalSessionCloser;

#[async_trait]
impl PortalSessionCloser for ZbusPortalSessionCloser {
    async fn close_session(&self, conn: Option<&zbus::Connection>, session: OwnedObjectPath) {
        let Some(conn) = conn else {
            return;
        };
        let Ok(proxy) = zbus::Proxy::new(conn, SERVICE, &session, SESSION_INTERFACE).await else {
            return;
        };
        let _ = proxy.call::<_, _, ()>(SESSION_CLOSE_METHOD, &()).await;
    }
}

pub(super) struct PortalHotkeyRegistrar<C = ZbusPortalSessionCloser> {
    conn: Option<zbus::Connection>,
    session: Option<OwnedObjectPath>,
    signal_task: Option<tokio::task::JoinHandle<()>>,
    session_closer: C,
}

impl PortalHotkeyRegistrar {
    pub(super) const fn new() -> Self {
        Self {
            conn: None,
            session: None,
            signal_task: None,
            session_closer: ZbusPortalSessionCloser,
        }
    }
}

async fn release_session_after_error<C: PortalSessionCloser>(
    session_closer: &C,
    conn: Option<&zbus::Connection>,
    session: OwnedObjectPath,
    error: HotkeyError,
) -> Result<(), HotkeyError> {
    session_closer.close_session(conn, session).await;
    Err(error)
}

fn accelerator_string(accelerator: &Accelerator) -> Result<String, HotkeyError> {
    let (modifiers, key) = accelerator_tokens(accelerator)?;
    let mut converted = Vec::with_capacity(modifiers.len() + 1);
    for modifier in modifiers {
        converted.push(match modifier {
            "Control" => "CTRL",
            "Alt" => "ALT",
            "Shift" => "SHIFT",
            "Meta" | "Super" => "LOGO",
            _ => return Err(HotkeyError::InvalidAccelerator(accelerator.raw.clone())),
        });
    }
    let key = match key {
        "Space" => "space".to_string(),
        "Enter" => "Return".to_string(),
        "Backspace" => "BackSpace".to_string(),
        "PageUp" => "Page_Up".to_string(),
        "PageDown" => "Page_Down".to_string(),
        "-" => "minus".to_string(),
        one if one.len() == 1 && one.as_bytes()[0].is_ascii_alphabetic() => {
            one.to_ascii_lowercase()
        }
        other
            if other
                .chars()
                .all(|character| character.is_ascii_alphanumeric()) =>
        {
            other.to_string()
        }
        _ => return Err(HotkeyError::InvalidAccelerator(accelerator.raw.clone())),
    };
    converted.push(&key);
    Ok(converted.join("+"))
}

fn shortcut_properties(
    accelerator: &Accelerator,
) -> Result<HashMap<String, Value<'static>>, HotkeyError> {
    let mut properties = HashMap::new();
    properties.insert(
        "preferred_trigger".to_string(),
        Value::Str(accelerator_string(accelerator)?.into()),
    );
    properties.insert("description".to_string(), Value::Str("Claim Panel".into()));
    Ok(properties)
}

fn request_path(conn: &zbus::Connection, token: &str) -> Result<OwnedObjectPath, HotkeyError> {
    let sender = conn
        .unique_name()
        .ok_or_else(|| HotkeyError::DbusError("session bus has no unique name".into()))?
        .as_str()
        .trim_start_matches(':')
        .replace('.', "_");
    OwnedObjectPath::try_from(format!(
        "/org/freedesktop/portal/desktop/request/{sender}/{token}"
    ))
    .map_err(|error| HotkeyError::DbusError(format!("request path: {error}")))
}

fn decode_response(signal: &zbus::Message) -> Result<HashMap<String, OwnedValue>, HotkeyError> {
    let (response, results): (u32, HashMap<String, OwnedValue>) = signal
        .body()
        .deserialize()
        .map_err(|error| HotkeyError::DbusError(format!("deserialize Response: {error}")))?;
    match response {
        0 => Ok(results),
        1 => Err(HotkeyError::DbusError("user cancelled".into())),
        _ => Err(HotkeyError::DbusError(format!(
            "portal request failed: response={response}"
        ))),
    }
}

fn decode_session_handle(
    results: &HashMap<String, OwnedValue>,
) -> Result<OwnedObjectPath, HotkeyError> {
    let value = results
        .get("session_handle")
        .ok_or_else(|| HotkeyError::DbusError("portal did not return session_handle".into()))?;
    let path = value.downcast_ref::<&str>().map_err(|error| {
        HotkeyError::DbusError(format!("session_handle is not a string: {error}"))
    })?;
    OwnedObjectPath::try_from(path)
        .map_err(|error| HotkeyError::DbusError(format!("invalid session_handle: {error}")))
}

async fn create_session(conn: &zbus::Connection) -> Result<OwnedObjectPath, HotkeyError> {
    let proxy = zbus::Proxy::new(conn, SERVICE, PATH, INTERFACE)
        .await
        .map_err(|error| HotkeyError::DbusError(format!("portal proxy: {error}")))?;
    let expected_path = request_path(conn, "dormant_tray_create")?;
    let request_proxy = zbus::Proxy::new(conn, SERVICE, &expected_path, REQUEST_INTERFACE)
        .await
        .map_err(|error| HotkeyError::DbusError(format!("request proxy: {error}")))?;
    let mut responses = request_proxy
        .receive_signal("Response")
        .await
        .map_err(|error| HotkeyError::DbusError(format!("signal subscribe: {error}")))?;

    let mut options = HashMap::new();
    options.insert(
        "handle_token".to_string(),
        Value::Str("dormant_tray_create".into()),
    );
    options.insert(
        "session_handle_token".to_string(),
        Value::Str("dormant_tray_claim".into()),
    );
    let returned_path: OwnedObjectPath = proxy
        .call("CreateSession", &(options,))
        .await
        .map_err(|error| HotkeyError::DbusError(format!("CreateSession: {error}")))?;
    if returned_path != expected_path {
        return Err(HotkeyError::DbusError(format!(
            "CreateSession returned unexpected request path {returned_path}"
        )));
    }
    let response = responses.next().await.ok_or_else(|| {
        HotkeyError::DbusError("portal request stream ended before response".into())
    })?;
    let session = decode_session_handle(&decode_response(&response)?)?;
    debug!(%session, "portal session created");
    Ok(session)
}

async fn bind_shortcut(
    conn: &zbus::Connection,
    session: &ObjectPath<'_>,
    accelerator: &Accelerator,
) -> Result<(), HotkeyError> {
    let proxy = zbus::Proxy::new(conn, SERVICE, PATH, INTERFACE)
        .await
        .map_err(|error| HotkeyError::DbusError(format!("portal proxy: {error}")))?;
    let expected_path = request_path(conn, "dormant_tray_bind")?;
    let request_proxy = zbus::Proxy::new(conn, SERVICE, &expected_path, REQUEST_INTERFACE)
        .await
        .map_err(|error| HotkeyError::DbusError(format!("request proxy: {error}")))?;
    let mut responses = request_proxy
        .receive_signal("Response")
        .await
        .map_err(|error| HotkeyError::DbusError(format!("signal subscribe: {error}")))?;

    let shortcuts = vec![("claim_panel".to_string(), shortcut_properties(accelerator)?)];
    let mut options = HashMap::new();
    options.insert(
        "handle_token".to_string(),
        Value::Str("dormant_tray_bind".into()),
    );
    let returned_path: OwnedObjectPath = proxy
        .call("BindShortcuts", &(session, shortcuts, "", options))
        .await
        .map_err(|error| {
            if error.to_string().contains("shortcut") || error.to_string().contains("invalid") {
                HotkeyError::InvalidAccelerator(accelerator.raw.clone())
            } else {
                HotkeyError::DbusError(format!("BindShortcuts: {error}"))
            }
        })?;
    if returned_path != expected_path {
        return Err(HotkeyError::DbusError(format!(
            "BindShortcuts returned unexpected request path {returned_path}"
        )));
    }
    let response = responses.next().await.ok_or_else(|| {
        HotkeyError::DbusError("portal request stream ended before response".into())
    })?;
    let _results = decode_response(&response)?;
    debug!(shortcut = %accelerator, "shortcut bound through portal");
    Ok(())
}

#[async_trait]
impl<C: PortalSessionCloser> HotkeyRegistrar for PortalHotkeyRegistrar<C> {
    async fn register_claim(
        &mut self,
        accelerator: &Accelerator,
        target: &str,
        tx: UnboundedSender<Action>,
    ) -> Result<(), HotkeyError> {
        self.unregister_claim().await;
        let conn = zbus::Connection::session()
            .await
            .map_err(|error| HotkeyError::DbusError(format!("session bus: {error}")))?;
        let session = create_session(&conn).await?;
        let session = match bind_shortcut(&conn, &session, accelerator).await {
            Ok(()) => session,
            Err(error) => {
                return release_session_after_error(
                    &self.session_closer,
                    Some(&conn),
                    session,
                    error,
                )
                .await;
            }
        };
        let target = target.to_string();
        let listener_conn = conn.clone();
        let listener_session = session.clone();
        let signal_task = tokio::spawn(async move {
            if let Err(error) =
                listen_for_activation(listener_conn, listener_session.into(), &target, tx).await
            {
                warn!(error = %error, "portal activation listener exited");
            }
        });
        self.conn = Some(conn);
        self.session = Some(session);
        self.signal_task = Some(signal_task);
        Ok(())
    }

    async fn unregister_claim(&mut self) {
        if let Some(task) = self.signal_task.take() {
            task.abort();
        }
        if let Some(session) = self.session.take() {
            self.session_closer
                .close_session(self.conn.as_ref(), session)
                .await;
        }
        self.conn = None;
    }
}

async fn listen_for_activation(
    conn: zbus::Connection,
    session: ObjectPath<'static>,
    target: &str,
    tx: UnboundedSender<Action>,
) -> Result<(), HotkeyError> {
    let proxy = zbus::Proxy::new(&conn, SERVICE, PATH, INTERFACE)
        .await
        .map_err(|error| HotkeyError::DbusError(format!("portal proxy: {error}")))?;
    let mut stream = proxy
        .receive_signal("Activated")
        .await
        .map_err(|error| HotkeyError::DbusError(format!("signal subscribe: {error}")))?;
    while let Some(signal) = stream.next().await {
        match is_claim_activation(&signal, &session) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) => {
                warn!(error = %error, "ignored malformed portal Activated signal");
                continue;
            }
        }
        if tx.send(switch_to_local_action(target)).is_err() {
            break;
        }
        debug!(%target, "switch hotkey activated via portal");
    }
    Ok(())
}

fn is_claim_activation(signal: &zbus::Message, session: &ObjectPath<'_>) -> zbus::Result<bool> {
    let body = signal.body();
    let (message_session, shortcut_id, _timestamp, _options): (
        ObjectPath<'_>,
        String,
        u64,
        HashMap<String, Value>,
    ) = body.deserialize()?;
    Ok(message_session.as_str() == session.as_str() && shortcut_id == "claim_panel")
}

#[cfg(test)]
mod tests {
    use std::{
        future::pending,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use super::*;
    use tokio::sync::Notify;

    struct FakeSessionCloser {
        closed_sessions: Arc<Mutex<Vec<String>>>,
    }

    struct NotifyOnDrop(Arc<Notify>);

    impl Drop for NotifyOnDrop {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }

    #[async_trait]
    impl PortalSessionCloser for FakeSessionCloser {
        async fn close_session(&self, _conn: Option<&zbus::Connection>, session: OwnedObjectPath) {
            self.closed_sessions
                .lock()
                .unwrap()
                .push(session.to_string());
        }
    }

    #[test]
    fn accelerator_conversion_matches_xdg_wire_format() {
        assert_eq!(
            accelerator_string(&Accelerator::parse("Meta+F12").unwrap()).unwrap(),
            "LOGO+F12"
        );
        assert_eq!(
            accelerator_string(&Accelerator::parse("Control+Alt+Space").unwrap()).unwrap(),
            "CTRL+ALT+space"
        );
    }

    #[test]
    fn named_and_letter_keys_use_portal_accelerator_spelling() {
        for (configured, expected) in [
            ("Shift+Enter", "SHIFT+Return"),
            ("Alt+Backspace", "ALT+BackSpace"),
            ("Control+PageUp", "CTRL+Page_Up"),
            ("Super+PageDown", "LOGO+Page_Down"),
            ("Shift+-", "SHIFT+minus"),
            ("Meta+A", "LOGO+a"),
            ("Meta+1", "LOGO+1"),
        ] {
            let accelerator = Accelerator::parse(configured).unwrap();
            assert_eq!(
                accelerator_string(&accelerator).as_deref().ok(),
                Some(expected),
                "the portal must receive {expected} for {configured}"
            );
        }
        let unsupported = Accelerator::parse("Meta+F@").unwrap();
        assert!(
            matches!(accelerator_string(&unsupported), Err(HotkeyError::InvalidAccelerator(value)) if value == "Meta+F@"),
            "portal key names must reject unsupported punctuation"
        );
    }

    #[test]
    fn protocol_decodes_string_session_and_uses_preferred_trigger() {
        let mut results = HashMap::new();
        results.insert(
            "session_handle".to_string(),
            OwnedValue::try_from(Value::Str(
                "/org/freedesktop/portal/desktop/session/1_42/dormant".into(),
            ))
            .unwrap(),
        );
        assert_eq!(
            decode_session_handle(&results).unwrap().as_str(),
            "/org/freedesktop/portal/desktop/session/1_42/dormant"
        );
        let shortcut = shortcut_properties(&Accelerator::parse("Meta+F12").unwrap()).unwrap();
        assert_eq!(
            shortcut
                .get("preferred_trigger")
                .unwrap()
                .downcast_ref::<&str>()
                .unwrap(),
            "LOGO+F12"
        );
        assert!(!shortcut.contains_key("shortcut"));
    }

    #[test]
    fn portal_response_codes_distinguish_success_cancellation_and_failure() {
        let response_message = |code: u32| {
            let values = HashMap::from([("sentinel".to_owned(), OwnedValue::from(42u32))]);
            zbus::Message::signal(PATH, REQUEST_INTERFACE, "Response")
                .unwrap()
                .build(&(code, values))
                .unwrap()
        };
        assert!(
            decode_response(&response_message(0))
                .is_ok_and(|values| values.contains_key("sentinel")),
            "portal response code zero must retain its result values"
        );
        assert!(
            matches!(decode_response(&response_message(1)), Err(HotkeyError::DbusError(error)) if error == "user cancelled"),
            "portal response code one must report user cancellation"
        );
        assert!(
            matches!(decode_response(&response_message(2)), Err(HotkeyError::DbusError(error)) if error == "portal request failed: response=2"),
            "portal response code two must report a failure"
        );
    }

    #[test]
    fn portal_activation_requires_both_the_session_and_shortcut_id() {
        let expected_session = ObjectPath::try_from("/session/expected").unwrap();
        for (path, id, expected) in [
            ("/session/expected", "claim_panel", true),
            ("/session/expected", "other", false),
            ("/session/other", "claim_panel", false),
        ] {
            let message_session = ObjectPath::try_from(path).unwrap();
            let options = HashMap::<String, OwnedValue>::new();
            let signal = zbus::Message::signal(PATH, INTERFACE, "Activated")
                .unwrap()
                .build(&(message_session, id, 0u64, options))
                .unwrap();
            assert_eq!(
                is_claim_activation(&signal, &expected_session).unwrap(),
                expected,
                "a portal signal must match both session and shortcut: {path}, {id}"
            );
        }
    }

    #[test]
    fn portal_session_close_targets_xdg_session_interface() {
        assert_eq!(SERVICE, "org.freedesktop.portal.Desktop");
        assert_eq!(SESSION_INTERFACE, "org.freedesktop.portal.Session");
        assert_eq!(SESSION_CLOSE_METHOD, "Close");
    }

    struct SessionEndpoint(Arc<std::sync::atomic::AtomicBool>);

    #[zbus::interface(name = "org.freedesktop.portal.Session")]
    impl SessionEndpoint {
        fn close(&self) {
            self.0.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    #[tokio::test]
    async fn concrete_session_closer_sends_close_to_the_session_object() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::net::UnixStream;
        use zbus::connection::Builder;

        let path = "/org/freedesktop/portal/desktop/session/test/claim";
        let closed = Arc::new(AtomicBool::new(false));
        let (server, client) = UnixStream::pair().unwrap();
        let server = Builder::unix_stream(server)
            .server(zbus::Guid::generate())
            .unwrap()
            .p2p()
            .serve_at(path, SessionEndpoint(Arc::clone(&closed)))
            .unwrap();
        let client = Builder::unix_stream(client).p2p();
        let (_server, client) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::try_join!(server.build(), client.build())
        })
        .await
        .expect("the isolated peer connection must start")
        .unwrap();

        tokio::time::timeout(
            Duration::from_secs(2),
            ZbusPortalSessionCloser.close_session(Some(&client), path.try_into().unwrap()),
        )
        .await
        .expect("the portal peer must reply to the close call");
        assert!(
            closed.load(Ordering::Relaxed),
            "the concrete closer must call Close on the exact portal session path"
        );
        assert!(
            matches!(request_path(&client, "dormant_tray_bind"), Err(HotkeyError::DbusError(message)) if message == "session bus has no unique name"),
            "a peer without a unique name must not produce a portal request path"
        );
    }

    #[tokio::test]
    async fn portal_requests_reject_a_peer_without_a_session_bus_identity() {
        use tokio::net::UnixStream;
        use zbus::connection::Builder;

        let (server, client) = UnixStream::pair().unwrap();
        let server = Builder::unix_stream(server)
            .server(zbus::Guid::generate())
            .unwrap()
            .p2p();
        let client = Builder::unix_stream(client).p2p();
        let (_server, client) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::try_join!(server.build(), client.build())
        })
        .await
        .expect("start an isolated peer with no session bus identity")
        .unwrap();

        let is_missing_name = |err: &HotkeyError| matches!(err, HotkeyError::DbusError(detail) if detail == "session bus has no unique name");
        assert!(
            matches!(create_session(&client).await, Err(err) if is_missing_name(&err)),
            "CreateSession must not report success without a session bus identity"
        );
        let session =
            ObjectPath::try_from("/org/freedesktop/portal/desktop/session/test/claim").unwrap();
        let accelerator = Accelerator::parse("Meta+F12").unwrap();
        assert!(
            matches!(bind_shortcut(&client, &session, &accelerator).await, Err(err) if is_missing_name(&err)),
            "BindShortcuts must not report success without a session bus identity"
        );
    }

    struct PortalBus {
        client_name: &'static str,
        portal_owner: &'static str,
        matches: Mutex<std::collections::HashSet<String>>,
    }

    #[zbus::interface(name = "org.freedesktop.DBus")]
    impl PortalBus {
        fn hello(&self) -> &'static str {
            self.client_name
        }

        fn get_name_owner(&self, name: &str) -> &'static str {
            assert_eq!(name, "org.freedesktop.portal.Desktop");
            self.portal_owner
        }

        fn add_match(&self, rule: &str) -> zbus::fdo::Result<()> {
            if rule.contains("Activated") {
                return Err(zbus::fdo::Error::AccessDenied("subscription denied".into()));
            }
            self.matches.lock().unwrap().insert(rule.into());
            Ok(())
        }

        fn remove_match(&self, rule: &str) {
            self.matches.lock().unwrap().remove(rule);
        }
    }

    struct PortalEndpoint(OwnedObjectPath);

    #[zbus::interface(name = "org.freedesktop.portal.GlobalShortcuts")]
    impl PortalEndpoint {
        fn create_session(&self, options: HashMap<String, OwnedValue>) -> OwnedObjectPath {
            assert!(options.into_keys().any(|name| name == "handle_token"));
            self.0.clone()
        }

        fn bind_shortcuts(
            &self,
            session: OwnedObjectPath,
            shortcuts: Vec<(String, HashMap<String, OwnedValue>)>,
            parent_window: &str,
            options: HashMap<String, OwnedValue>,
        ) -> zbus::fdo::Result<OwnedObjectPath> {
            assert!(shortcuts.into_iter().any(|(id, _)| id == "claim_panel"));
            assert_eq!(parent_window, "");
            assert!(options.into_keys().any(|name| name == "handle_token"));
            let session: ObjectPath<'static> = session.into();
            if session.as_str().ends_with("/rejected") {
                return Err(zbus::fdo::Error::InvalidArgs("invalid accelerator".into()));
            }
            Ok(self.0.clone())
        }
    }

    #[tokio::test]
    async fn portal_reports_registration_protocol_failures() {
        use tokio::net::UnixStream;
        use tokio::time::timeout;
        use zbus::connection::Builder;

        let deadline = Duration::from_secs(2);
        let (server, client) = UnixStream::pair().unwrap();
        let server = Builder::unix_stream(server)
            .server(zbus::Guid::generate())
            .unwrap()
            .p2p()
            .serve_at(
                "/org/freedesktop/DBus",
                PortalBus {
                    client_name: ":1.42",
                    portal_owner: ":1.43",
                    matches: Mutex::default(),
                },
            )
            .unwrap()
            .serve_at(
                "/org/freedesktop/portal/desktop",
                PortalEndpoint(
                    "/org/freedesktop/portal/desktop/request/1_99/another_request"
                        .try_into()
                        .unwrap(),
                ),
            )
            .unwrap();
        let client = Builder::unix_stream(client);
        let (_server, client) = timeout(deadline, async {
            tokio::try_join!(server.build(), client.build())
        })
        .await
        .expect("start an isolated peer with a fake bus identity")
        .unwrap();

        let created = timeout(deadline, create_session(&client)).await;
        assert!(
            matches!(&created, Ok(Err(HotkeyError::DbusError(detail)))
                if detail.starts_with("CreateSession returned unexpected request path")),
            "CreateSession must reject a request path from another client: {created:?}"
        );
        let session =
            ObjectPath::try_from("/org/freedesktop/portal/desktop/session/test/claim").unwrap();
        let accelerator = Accelerator::parse("Meta+F12").unwrap();
        let bound = timeout(deadline, bind_shortcut(&client, &session, &accelerator)).await;
        assert!(
            matches!(&bound, Ok(Err(HotkeyError::DbusError(detail)))
                if detail.starts_with("BindShortcuts returned unexpected request path")),
            "BindShortcuts must reject a request path from another client: {bound:?}"
        );
        let rejected_session =
            ObjectPath::try_from("/org/freedesktop/portal/desktop/session/test/rejected").unwrap();
        let rejected = timeout(
            deadline,
            bind_shortcut(&client, &rejected_session, &accelerator),
        )
        .await;
        assert!(
            matches!(&rejected, Ok(Err(HotkeyError::InvalidAccelerator(key))) if key == "Meta+F12"),
            "BindShortcuts must report the configured key if the portal rejects it: {rejected:?}"
        );

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let listen = timeout(
            deadline,
            listen_for_activation(client, session, "display", tx),
        )
        .await;
        assert!(
            matches!(&listen, Ok(Err(HotkeyError::DbusError(detail)))
                if detail.starts_with("signal subscribe:") && detail.contains("subscription denied")),
            "the portal listener must report a denied subscription: {listen:?}"
        );
    }

    #[test]
    fn drop_without_registration_does_not_panic() {
        drop(PortalHotkeyRegistrar::new());
    }

    #[tokio::test]
    async fn unregister_claim_closes_portal_session() {
        let closed_sessions = Arc::new(Mutex::new(Vec::new()));
        let mut registrar = PortalHotkeyRegistrar {
            conn: None,
            session: Some(
                OwnedObjectPath::try_from("/org/freedesktop/portal/desktop/session/1_42/dormant")
                    .unwrap(),
            ),
            signal_task: None,
            session_closer: FakeSessionCloser {
                closed_sessions: Arc::clone(&closed_sessions),
            },
        };

        registrar.unregister_claim().await;

        assert_eq!(
            *closed_sessions.lock().unwrap(),
            vec!["/org/freedesktop/portal/desktop/session/1_42/dormant"]
        );
        assert!(registrar.session.is_none());
    }

    #[tokio::test]
    async fn unregister_claim_aborts_activation_listener() {
        let started = Arc::new(Notify::new());
        let task_dropped = Arc::new(Notify::new());
        let task_started = Arc::clone(&started);
        let task_drop_notify = Arc::clone(&task_dropped);
        let signal_task = tokio::spawn(async move {
            task_started.notify_one();
            let _notify_on_drop = NotifyOnDrop(task_drop_notify);
            pending::<()>().await;
        });
        started.notified().await;
        let mut registrar = PortalHotkeyRegistrar {
            conn: None,
            session: None,
            signal_task: Some(signal_task),
            session_closer: FakeSessionCloser {
                closed_sessions: Arc::new(Mutex::new(Vec::new())),
            },
        };

        registrar.unregister_claim().await;

        tokio::time::timeout(Duration::from_secs(1), task_dropped.notified())
            .await
            .expect("aborting the activation listener must drop its future");
    }

    #[tokio::test]
    async fn failed_registration_releases_new_portal_session() {
        let closed_sessions = Arc::new(Mutex::new(Vec::new()));
        let closer = FakeSessionCloser {
            closed_sessions: Arc::clone(&closed_sessions),
        };
        let result = release_session_after_error(
            &closer,
            None,
            OwnedObjectPath::try_from("/org/freedesktop/portal/desktop/session/1_42/dormant")
                .unwrap(),
            HotkeyError::InvalidAccelerator("Meta+F13".into()),
        )
        .await;

        assert_eq!(
            *closed_sessions.lock().unwrap(),
            vec!["/org/freedesktop/portal/desktop/session/1_42/dormant"]
        );
        assert!(
            matches!(result, Err(HotkeyError::InvalidAccelerator(value)) if value == "Meta+F13")
        );
    }
}
