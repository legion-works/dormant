//! Socket-pair tests for Wayland idle notifications and source selection.

use super::{ActivityRule, IdleSource as _, WaylandIdleNotifier, create_source};
use dormant_core::config::{IdleSource, IdleTimeUnit};
use dormant_core::rules::{ControlMsg, InhibitorKind};
use dormant_core::types::RuleId;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{Read as _, Write as _};
use std::os::unix::net::UnixStream;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use wayland_client::Connection;

tokio::task_local! {
    pub(super) static WAYLAND_PEER: RefCell<VecDeque<Option<Connection>>>;
}

fn peers(
    connections: impl IntoIterator<Item = Option<Connection>>,
) -> RefCell<VecDeque<Option<Connection>>> {
    RefCell::new(connections.into_iter().collect())
}

const DEADLINE: Duration = Duration::from_secs(2);
const DISPLAY: u32 = 1;
const SEAT_GLOBAL: u32 = 10;
const NOTIFIER_GLOBAL: u32 = 11;

fn word(bytes: &[u8], i: usize) -> u32 {
    u32::from_ne_bytes(bytes[i * 4..(i + 1) * 4].try_into().unwrap())
}

fn event(socket: &mut UnixStream, object: u32, opcode: u16, payload: &[u8]) {
    let size = u32::try_from(payload.len() + 8).unwrap();
    socket.write_all(&object.to_ne_bytes()).unwrap();
    socket
        .write_all(&(size << 16 | u32::from(opcode)).to_ne_bytes())
        .unwrap();
    socket.write_all(payload).unwrap();
}

fn global(socket: &mut UnixStream, registry: u32, name: u32, interface: &[u8], version: u32) {
    let mut payload = name.to_ne_bytes().to_vec();
    payload.extend(u32::try_from(interface.len() + 1).unwrap().to_ne_bytes());
    payload.extend(interface);
    payload.resize((payload.len() + 1).next_multiple_of(4), 0);
    payload.extend(version.to_ne_bytes());
    event(socket, registry, 0, &payload);
}

fn fake_peer(version: Option<u32>) -> (Connection, FakePeer) {
    let (client, mut server) = UnixStream::pair().unwrap();
    server.set_read_timeout(Some(DEADLINE)).unwrap();
    server.set_write_timeout(Some(DEADLINE)).unwrap();
    let (registered, request) = oneshot::channel();
    let (resume, resumed) = std::sync::mpsc::channel();
    let (disconnect, disconnected) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let (mut registry, mut notifier) = (0, 0);
        let mut notification = None;
        let mut registered = Some(registered);
        let mut header = [0; 8];
        while server.read_exact(&mut header).is_ok() {
            let object = word(&header, 0);
            let flags = word(&header, 1);
            let opcode = flags & 0xffff;
            let mut payload = vec![0; usize::try_from(flags >> 16).unwrap() - 8];
            server.read_exact(&mut payload).unwrap();
            match (object, opcode) {
                (DISPLAY, 0) => {
                    let callback = word(&payload, 0);
                    event(&mut server, callback, 0, &0u32.to_ne_bytes());
                    event(&mut server, DISPLAY, 1, &callback.to_ne_bytes());
                    if let Some(notification) = notification {
                        event(&mut server, notification, 0, &[]);
                        if resumed.recv_timeout(DEADLINE * 2).is_ok() {
                            event(&mut server, notification, 1, &[]);
                            let _ = disconnected.recv_timeout(DEADLINE * 2);
                        }
                        break;
                    }
                }
                (DISPLAY, 1) => {
                    registry = word(&payload, 0);
                    global(&mut server, registry, SEAT_GLOBAL, b"wl_seat", 7);
                    if let Some(version) = version {
                        global(
                            &mut server,
                            registry,
                            NOTIFIER_GLOBAL,
                            b"ext_idle_notifier_v1",
                            version,
                        );
                    }
                }
                (object, 0) if object == registry => {
                    if word(&payload, 0) == NOTIFIER_GLOBAL {
                        notifier = word(&payload, payload.len() / 4 - 1);
                    }
                }
                (object, 1 | 2) if object == notifier => {
                    notification = Some(word(&payload, 0));
                    let tx = registered
                        .take()
                        .expect("one idle notification per connection");
                    let _ = tx.send((opcode, word(&payload, 1)));
                }
                other => panic!("unexpected fake Wayland request: {other:?}"),
            }
        }
    });
    (
        Connection::from_socket(client).unwrap(),
        FakePeer {
            request,
            resume,
            disconnect,
        },
    )
}

struct FakePeer {
    request: oneshot::Receiver<(u32, u32)>,
    resume: std::sync::mpsc::Sender<()>,
    disconnect: std::sync::mpsc::Sender<()>,
}

async fn read_edge(rx: &mut mpsc::Receiver<ControlMsg>, reason: &str) -> bool {
    let message = tokio::time::timeout(DEADLINE, rx.recv())
        .await
        .unwrap_or_else(|_| panic!("{reason}: missing edge"));
    match message {
        Some(ControlMsg::SetInhibited {
            rule: Some(rule),
            kind: InhibitorKind::UserActivity,
            inhibited,
        }) if rule.0 == "panel" => inhibited,
        other => panic!("{reason}: wrong edge {other:?}"),
    }
}

async fn expect_edge(rx: &mut mpsc::Receiver<ControlMsg>, expected: bool, reason: &str) {
    assert_eq!(
        read_edge(rx, reason).await,
        expected,
        "{reason}: wrong edge"
    );
}

fn activity_rules() -> Vec<ActivityRule> {
    vec![ActivityRule {
        rule: RuleId("panel".into()),
        idle_threshold: Duration::from_millis(1500),
    }]
}

#[tokio::test]
async fn wayland_v2_requests_input_idle_and_v1_requests_legacy_idle() {
    for (version, opcode) in [(1, 1), (2, 2), (3, 2)] {
        let (client, peer) = fake_peer(Some(version));
        let (tx, mut rx) = mpsc::channel(4);
        let (idle_tx, idle_rx) = crate::idle_observation::idle_observation_channel();
        let cancel = CancellationToken::new();
        let source = Box::new(WaylandIdleNotifier::new(
            activity_rules(),
            Duration::from_millis(1500),
            Some(idle_tx),
        ));
        let task =
            tokio::spawn(WAYLAND_PEER.scope(peers([Some(client)]), source.run(tx, cancel.clone())));

        let request = tokio::time::timeout(DEADLINE, peer.request)
            .await
            .expect("Wayland must register an idle notification")
            .expect("Wayland must register an idle notification");
        assert_eq!(
            request,
            (opcode, 1500),
            "Wayland v{version} must register the matching notification request"
        );

        if read_edge(&mut rx, "Wayland idled releases inhibition").await {
            expect_edge(&mut rx, false, "Wayland idled releases inhibition").await;
        }
        let idle = idle_rx.borrow().clone();
        assert_eq!(
            crate::idle_observation::idle_ms(&idle, idle.observed_at),
            Some(1500),
            "Wayland idled marks activity at the notifier threshold"
        );
        peer.resume.send(()).unwrap();
        expect_edge(&mut rx, true, "Wayland resumed asserts inhibition").await;
        let active = idle_rx.borrow().clone();
        assert_eq!(
            active.last_activity,
            Some(active.observed_at),
            "Wayland resumed records fresh activity"
        );
        peer.disconnect.send(()).unwrap();
        expect_edge(&mut rx, false, "Wayland disconnect releases inhibition").await;
        assert!(
            !idle_rx.borrow().available,
            "Wayland disconnect invalidates the idle observation"
        );
        cancel.cancel();
        tokio::time::timeout(DEADLINE, task)
            .await
            .expect("Wayland reconnect must stop on cancellation")
            .unwrap();
    }
}

#[tokio::test]
async fn wayland_probe_requires_the_idle_notifier_global() {
    for version in [None, Some(1)] {
        let (client, _peer) = fake_peer(version);
        let available = WAYLAND_PEER
            .scope(peers([Some(client)]), async {
                WaylandIdleNotifier::available()
            })
            .await;
        assert_eq!(
            available,
            version.is_some(),
            "only the idle notifier global makes Wayland available"
        );
    }
    let disconnected = WAYLAND_PEER
        .scope(peers([]), async { WaylandIdleNotifier::available() })
        .await;
    assert!(
        !disconnected,
        "a failed Wayland connection must be unavailable"
    );
}

#[tokio::test]
async fn explicit_and_auto_modes_fall_back_to_dbus_without_notifier() {
    for mode in [IdleSource::Wayland, IdleSource::Auto] {
        let (client, _peer) = fake_peer(None);
        let (_server, dbus) =
            super::tests::fake_idle_bus(std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0)))
                .await;
        let (ctl, mut messages) = mpsc::channel(4);
        let cancel = CancellationToken::new();
        let cancel_task = cancel.clone();
        let task = tokio::spawn(WAYLAND_PEER.scope(peers([Some(client)]), async move {
            let source = create_source(
                mode,
                activity_rules(),
                DEADLINE,
                IdleTimeUnit::Ms,
                crate::macos_idle::MacosIdleGuardConfig::default(),
                None,
            )
            .expect("missing Wayland must select a fallback source");
            super::tests::IDLE_BUS
                .scope(Some(dbus), source.run(ctl, cancel_task))
                .await;
        }));
        expect_edge(&mut messages, true, "missing Wayland must choose DBus").await;
        cancel.cancel();
        tokio::time::timeout(DEADLINE, task).await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn explicit_and_auto_modes_select_supported_wayland() {
    for mode in [IdleSource::Wayland, IdleSource::Auto] {
        let (registry, _registry_peer) = fake_peer(Some(2));
        let (client, peer) = fake_peer(Some(2));
        let (ctl, _messages) = mpsc::channel(4);
        let cancel = CancellationToken::new();
        let cancel_task = cancel.clone();
        let task = tokio::spawn(WAYLAND_PEER.scope(
            peers([Some(registry), Some(client)]),
            async move {
                let source = create_source(
                    mode,
                    activity_rules(),
                    DEADLINE,
                    IdleTimeUnit::Ms,
                    crate::macos_idle::MacosIdleGuardConfig::default(),
                    None,
                )
                .expect("supported Wayland must produce an idle source");
                super::tests::IDLE_BUS
                    .scope(None, source.run(ctl, cancel_task))
                    .await;
            },
        ));
        assert_eq!(
            tokio::time::timeout(DEADLINE, peer.request)
                .await
                .ok()
                .and_then(Result::ok),
            Some((2, 1500)),
            "supported Wayland must produce an input-idle subscription"
        );
        cancel.cancel();
        tokio::time::timeout(DEADLINE, task).await.unwrap().unwrap();
    }
}
