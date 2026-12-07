//! MQTT synchronization for shared-display input locks.

use std::collections::BTreeMap;
use std::sync::Arc;

use dormant_core::config::defaults::INPUT_LOCK_MQTT_RECONNECT_DELAY;
use dormant_core::config::{Config, Credentials};
use dormant_core::rules::ControlMsg;
use dormant_sensors::mqtt::macos_local_network_hint;
use rumqttc::{AsyncClient, Event, MqttOptions, Packet, QoS};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use super::InputLocks;

impl InputLocks {
    fn receive(&self, cfg: &Config, topic: &str, payload: &[u8], retained: bool) -> bool {
        let code = match std::str::from_utf8(payload) {
            Ok("none") => Some(None),
            Ok(text) => text.parse::<u8>().ok().map(Some),
            Err(_) => None,
        };
        let Some(code) = code else {
            let mut preview = String::new();
            for byte in payload {
                let escaped = std::ascii::escape_default(*byte);
                if preview.len() + escaped.len() > 32 {
                    break;
                }
                preview.extend(escaped.map(char::from));
            }
            tracing::warn!(event = "input_lock_payload_invalid", %topic, payload_preview = %preview);
            return false;
        };
        let mut values = self.values();
        if let Some((_, pending)) = values.pending.get(topic) {
            if retained {
                return false;
            }
            if *pending == code {
                values.pending.remove(topic);
                return false;
            }
        }
        let mut changed = false;
        for (name, dc) in &cfg.displays {
            if dc.input_lock_topic.as_deref() == Some(topic)
                && code.is_none_or(|value| dc.accepts_input_lock(value))
            {
                values.pending.remove(topic);
                if values.overrides.get(name) != Some(&code) {
                    values.overrides.insert(name.clone(), code);
                    changed = true;
                }
            }
        }
        if changed && let Err(error) = self.persist(&values.overrides) {
            tracing::warn!(event = "input_lock_save_failed", %error);
        }
        changed
    }
}

/// Keep input locks in sync with retained MQTT values. Keep the last lock during an outage.
pub(crate) async fn sync_mqtt(
    locks: Arc<InputLocks>,
    mut config: watch::Receiver<Arc<Config>>,
    mut creds: watch::Receiver<Arc<Credentials>>,
    ctl: mpsc::Sender<ControlMsg>,
    cancel: CancellationToken,
) {
    loop {
        let cfg = config.borrow_and_update().clone();
        let creds_value = creds.borrow_and_update().clone();
        let sync = async {
            let topics: Vec<_> = cfg
                .displays
                .values()
                .filter_map(|dc| dc.input_lock_topic.as_deref())
                .collect();
            if topics.is_empty() {
                std::future::pending::<()>().await;
                return;
            }
            let Some((url, auth)) = crate::app::hook_mqtt_config(&cfg, &creds_value) else {
                return;
            };
            let Ok((host, port)) = dormant_core::mqtt::parse_broker_url(&url) else {
                return;
            };
            let client_id = format!(
                "dormant-lock-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            );
            let mut opts = MqttOptions::new(client_id, host, port);
            if let Some(auth) = auth {
                opts.set_credentials(auth.username, auth.password);
            }
            let mut outage_reported = false;
            loop {
                if let Err(error) = mqtt_session(
                    &locks,
                    &cfg,
                    &topics,
                    &ctl,
                    opts.clone(),
                    &mut outage_reported,
                )
                .await
                {
                    let hint = match error.downcast_ref::<rumqttc::ConnectionError>() {
                        Some(rumqttc::ConnectionError::Io(error)) => {
                            macos_local_network_hint(cfg!(target_os = "macos"), error)
                        }
                        _ => None,
                    };
                    if outage_reported {
                        tracing::debug!(event = "input_lock_mqtt_unavailable", %error, hint);
                    } else {
                        tracing::warn!(event = "input_lock_mqtt_unavailable", %error, hint, "keeping the last known input lock");
                        outage_reported = true;
                    }
                }
                tokio::time::sleep(INPUT_LOCK_MQTT_RECONNECT_DELAY).await;
            }
        };
        tokio::select! {
            () = cancel.cancelled() => return,
            result = config.changed() => if result.is_err() { return; },
            result = creds.changed() => if result.is_err() { return; },
            () = sync => tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(INPUT_LOCK_MQTT_RECONNECT_DELAY) => {},
            },
        }
    }
}

async fn mqtt_session(
    locks: &InputLocks,
    cfg: &Config,
    topics: &[&str],
    ctl: &mpsc::Sender<ControlMsg>,
    options: MqttOptions,
    outage_reported: &mut bool,
) -> anyhow::Result<()> {
    let (client, mut events) = AsyncClient::new(options, topics.len().saturating_mul(2).max(2));
    let mut sent = BTreeMap::new();
    let mut connected = false;
    loop {
        if connected {
            let values = locks.values();
            sent.retain(|topic, _| values.pending.contains_key(topic));
            for (topic, (display, code)) in &values.pending {
                if cfg
                    .displays
                    .get(display)
                    .is_none_or(|dc| dc.input_lock_topic.as_ref() != Some(topic))
                    || sent.get(topic) == Some(code)
                {
                    continue;
                }
                let payload = code.map_or_else(|| "none".to_owned(), |value| value.to_string());
                if client
                    .try_publish(topic, QoS::AtLeastOnce, true, payload)
                    .is_ok()
                {
                    sent.insert(topic.clone(), *code);
                }
            }
        }
        tokio::select! {
            () = locks.outgoing.notified() => {},
            event = events.poll() => match event? {
                Event::Incoming(Packet::ConnAck(_)) => {
                    *outage_reported = false;
                    for topic in topics {
                        client.try_subscribe(*topic, QoS::AtLeastOnce)?;
                    }
                    connected = true;
                }
                Event::Incoming(Packet::SubAck(ack)) if ack.return_codes.contains(&rumqttc::SubscribeReasonCode::Failure) => {
                    anyhow::bail!("broker refused input lock subscription");
                }
                Event::Incoming(Packet::Publish(packet))
                    if topics.contains(&packet.topic.as_str())
                        && locks.receive(cfg, &packet.topic, &packet.payload, packet.retain) => {
                    let _ = ctl.send(ControlMsg::SetInputLocks(locks.snapshot(cfg))).await;
                }
                _ => {}
            },
        }
    }
}

#[cfg(test)]
pub(super) use tests::log_capture;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input_lock::LockRequest;
    use dormant_core::types::DisplayId;
    use std::io;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tracing::instrument::WithSubscriber as _;

    struct LogWriter(mpsc::UnboundedSender<String>);

    impl io::Write for LogWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let _ = self.0.send(String::from_utf8_lossy(bytes).into_owned());
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    pub(in crate::input_lock) fn log_capture()
    -> (impl tracing::Subscriber, mpsc::UnboundedReceiver<String>) {
        log_capture_at_level(tracing::Level::INFO)
    }

    fn log_capture_at_level(
        level: tracing::Level,
    ) -> (impl tracing::Subscriber, mpsc::UnboundedReceiver<String>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(level)
            .with_writer(move || LogWriter(tx.clone()))
            .finish();
        (subscriber, rx)
    }

    fn config() -> Config {
        serde_json::from_value(serde_json::json!({
            "config_version": 1,
            "displays": { "panel": {
                "scope": "shared", "controllers": ["ddcci"], "shared_input_code": 15,
                "shared_peer_input_code": 16, "input_lock": 15, "input_lock_topic": "kvm/lock"
            } }
        }))
        .unwrap()
    }

    #[test]
    fn live_mqtt_lock_supersedes_pending_publish() {
        let cfg = config();
        let display = DisplayId("panel".into());
        let locks = InputLocks::default();
        locks
            .set(&cfg, &display, LockRequest::Lock(Some(15)))
            .unwrap();

        assert!(
            locks.receive(&cfg, "kvm/lock", b"16", false),
            "later live lock must supersede the pending publish"
        );
        assert_eq!(locks.code(&cfg, &display), Some(16));
        assert!(
            locks.values().pending.is_empty(),
            "superseded publish must not be retried"
        );
    }

    #[test]
    fn retained_mqtt_lock_does_not_supersede_pending_publish() {
        let cfg = config();
        let display = DisplayId("panel".into());
        let locks = InputLocks::default();
        locks
            .set(&cfg, &display, LockRequest::Lock(Some(15)))
            .unwrap();

        assert!(!locks.receive(&cfg, "kvm/lock", b"16", true));
        assert_eq!(locks.code(&cfg, &display), Some(15));
        assert_eq!(locks.values().pending["kvm/lock"].1, Some(15));
    }

    #[test]
    fn malformed_mqtt_payload_is_logged_and_preserves_the_lock() {
        let cfg = config();
        let display = DisplayId("panel".into());
        let locks = InputLocks::default();
        assert!(locks.receive(&cfg, "kvm/lock", b"16", true));
        let (subscriber, mut logs) = log_capture();
        tracing::subscriber::with_default(subscriber, || {
            for payload in [b"invalid".as_slice(), &[0xff; 40]] {
                assert!(!locks.receive(&cfg, "kvm/lock", payload, false));
                assert_eq!(locks.code(&cfg, &display), Some(16));
                let log = logs
                    .try_recv()
                    .expect("malformed lock payload must be logged");
                assert!(
                    log.contains("WARN") && log.contains("input_lock_payload_invalid"),
                    "{log}"
                );
                assert!(log.contains("topic=kvm/lock"), "{log}");
                let preview = log.split_once("payload_preview=").unwrap().1.trim_end();
                assert!(
                    preview.len() <= 32,
                    "preview must have at most 32 bytes: {log}"
                );
                assert_eq!(
                    preview,
                    if payload[0] == 0xff {
                        r"\xff\xff\xff\xff\xff\xff\xff\xff"
                    } else {
                        "invalid"
                    }
                );
                assert!(
                    logs.try_recv().is_err(),
                    "malformed payload must emit one warning"
                );
            }
        });
    }

    async fn packet(stream: &mut TcpStream, kind: u8) -> Vec<u8> {
        assert_eq!(stream.read_u8().await.unwrap(), kind);
        let len = stream.read_u8().await.unwrap();
        assert!(len < 128);
        let mut bytes = vec![0; usize::from(len)];
        stream.read_exact(&mut bytes).await.unwrap();
        bytes
    }

    #[tokio::test]
    async fn input_lock_mqtt_warns_once_per_outage() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cfg = config();
        cfg.publish.broker_url = Some(format!("mqtt://{}", listener.local_addr().unwrap()));
        let (_cfg_tx, cfg_rx) = watch::channel(Arc::new(cfg));
        let (_cred_tx, cred_rx) = watch::channel(Arc::new(Credentials::default()));
        let (ctl, _updates) = mpsc::channel(1);
        let cancel = CancellationToken::new();
        let (subscriber, mut logs) = log_capture_at_level(tracing::Level::DEBUG);
        let worker = sync_mqtt(
            Arc::new(InputLocks::default()),
            cfg_rx,
            cred_rx,
            ctl,
            cancel.clone(),
        )
        .with_subscriber(subscriber);

        let broker = async {
            let mut failures = Vec::new();
            for accept in [false, false, false, true] {
                let (mut stream, _) = listener.accept().await.unwrap();
                packet(&mut stream, 0x10).await;
                if accept {
                    stream.write_all(&[0x20, 2, 0, 0]).await.unwrap();
                    packet(&mut stream, 0x82).await;
                } else {
                    stream.write_all(&[0x20, 2, 0, 3]).await.unwrap();
                }
                drop(stream);
                loop {
                    let line = logs.recv().await.expect("input lock MQTT log");
                    if line.contains("input_lock_mqtt_unavailable") {
                        failures.push(line);
                        break;
                    }
                }
            }
            cancel.cancel();
            failures
        };
        let failures = tokio::time::timeout(Duration::from_secs(30), async {
            let ((), failures) = tokio::join!(worker, broker);
            failures
        })
        .await
        .expect("fake broker must reach all four failures");
        assert_eq!(
            failures[..3]
                .iter()
                .filter(|line| line.contains(" WARN "))
                .count(),
            1,
            "three failed attempts before CONNACK must emit exactly one WARN"
        );
        for line in [&failures[0], &failures[3]] {
            assert!(line.contains(" WARN "), "expected an outage WARN: {line}");
            assert!(line.contains("error="), "missing broker error: {line}");
            assert!(line.contains("keeping the last known input lock"), "{line}");
        }
        for line in &failures[1..3] {
            assert!(line.contains("DEBUG"), "expected a retry DEBUG: {line}");
        }
    }

    #[tokio::test]
    async fn input_lock_mqtt_retained_overrides_disk_and_changes_publish_retained() {
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cfg = config();
        cfg.publish.broker_url = Some(format!("mqtt://{}", listener.local_addr().unwrap()));
        let display = DisplayId("panel".into());
        let initial = InputLocks::load(dir.path());
        assert_eq!(initial.code(&cfg, &display), Some(15));
        initial
            .set(&cfg, &display, LockRequest::Lock(Some(16)))
            .unwrap();
        let locks = Arc::new(InputLocks::load(dir.path()));
        assert_eq!(
            locks.code(&cfg, &display),
            Some(16),
            "persisted override must win over config"
        );
        let (_cfg_tx, cfg_rx) = watch::channel(Arc::new(cfg.clone()));
        let (_cred_tx, cred_rx) = watch::channel(Arc::new(Credentials::default()));
        let (ctl, mut updates) = mpsc::channel(8);
        let cancel = CancellationToken::new();
        let worker = tokio::spawn(sync_mqtt(
            locks.clone(),
            cfg_rx,
            cred_rx,
            ctl,
            cancel.clone(),
        ));

        tokio::time::timeout(Duration::from_secs(5), async {
            let (mut stream, _) = listener.accept().await.unwrap();
            packet(&mut stream, 0x10).await;
            stream.write_all(&[0x20, 2, 0, 0]).await.unwrap();
            let subscription = packet(&mut stream, 0x82).await;
            assert_eq!(&subscription[4..subscription.len() - 1], b"kvm/lock");
            stream
                .write_all(&[0x90, 3, subscription[0], subscription[1], 1])
                .await
                .unwrap();
            stream
                .write_all(b"\x31\x0e\x00\x08kvm/locknone")
                .await
                .unwrap();
            let Some(ControlMsg::SetInputLocks(snapshot)) = updates.recv().await else {
                panic!("retained lock must update live status");
            };
            assert!(
                snapshot.is_empty(),
                "retained none must override the persisted code"
            );
            assert_eq!(InputLocks::load(dir.path()).code(&cfg, &display), None);

            locks.set(&cfg, &display, LockRequest::Lock(None)).unwrap();
            let publication = packet(&mut stream, 0x33).await;
            assert_eq!(&publication[2..10], b"kvm/lock");
            assert_eq!(
                &publication[12..],
                b"15",
                "lock must publish the configured default with the retain bit"
            );
            stream
                .write_all(&[0x40, 2, publication[10], publication[11]])
                .await
                .unwrap();
            locks.set(&cfg, &display, LockRequest::Unlock).unwrap();
            let publication = packet(&mut stream, 0x33).await;
            assert_eq!(
                &publication[12..],
                b"none",
                "unlock must publish none with the retain bit"
            );
        })
        .await
        .expect("broker exchange must complete");
        cancel.cancel();
        worker.await.unwrap();
    }
}
