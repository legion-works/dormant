//! Real broker tests for the daemon lock worker. See the `mqtt-integration` CI job.

use std::io;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dormant_core::config::{Config, Credentials};
use dormant_core::rules::ControlMsg;
use dormant_core::types::DisplayId;
use rumqttc::{AsyncClient, Event, MqttOptions, Packet, QoS};
use tempfile::TempDir;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::instrument::WithSubscriber as _;

use super::{InputLocks, LockRequest, input_lock_mqtt::log_capture, sync_mqtt};

const DEADLINE: Duration = Duration::from_secs(10);

fn mqtt_port() -> Option<u16> {
    if std::env::var("DORMANT_TEST_MQTT").as_deref() != Ok("1") {
        eprintln!("skipping mqtt integration test (DORMANT_TEST_MQTT != 1)");
        return None;
    }
    Some(
        std::env::var("DORMANT_TEST_MQTT_PORT")
            .map_or(Ok(1883), |value| value.parse())
            .expect("DORMANT_TEST_MQTT_PORT must be a valid u16"),
    )
}

fn unique_topic() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("dormant/it/input-lock/{}-{nanos}", std::process::id())
}

struct LockClient {
    dir: TempDir,
    config: Arc<Config>,
    locks: Arc<InputLocks>,
    display: DisplayId,
}

struct Worker {
    updates: mpsc::Receiver<ControlMsg>,
    logs: mpsc::UnboundedReceiver<String>,
    task: JoinHandle<()>,
    _config: watch::Sender<Arc<Config>>,
    _creds: watch::Sender<Arc<Credentials>>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl LockClient {
    fn new(port: u16, topic: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let locks = Arc::new(InputLocks::load(dir.path()));
        let config = serde_json::from_value(serde_json::json!({
            "config_version": 1,
            "publish": { "broker_url": format!("127.0.0.1:{port}") },
            "displays": { "panel": {
                "scope": "shared", "controllers": ["ddcci"], "shared_input_code": 15,
                "shared_peer_input_code": 16, "input_lock": 16, "input_lock_topic": topic
            } }
        }))
        .unwrap();
        Self {
            dir,
            config: Arc::new(config),
            locks,
            display: DisplayId("panel".into()),
        }
    }

    fn set(&self, request: LockRequest) {
        self.locks
            .set(&self.config, &self.display, request)
            .unwrap();
    }

    fn code(&self) -> Option<u8> {
        self.locks.code(&self.config, &self.display)
    }

    fn persisted(&self) -> Option<u8> {
        InputLocks::load(self.dir.path()).code(&self.config, &self.display)
    }

    fn start(&self) -> Worker {
        let (config, config_rx) = watch::channel(self.config.clone());
        let (creds, creds_rx) = watch::channel(Arc::new(Credentials::default()));
        let (ctl, updates) = mpsc::channel(8);
        let (subscriber, logs) = log_capture();
        let task = tokio::spawn(
            sync_mqtt(
                self.locks.clone(),
                config_rx,
                creds_rx,
                ctl,
                CancellationToken::new(),
            )
            .with_subscriber(subscriber),
        );
        Worker {
            updates,
            logs,
            task,
            _config: config,
            _creds: creds,
        }
    }

    async fn expect_update(&self, worker: &mut Worker, expected: Option<u8>, reason: &str) {
        let Ok(Some(ControlMsg::SetInputLocks(snapshot))) =
            timeout(DEADLINE, worker.updates.recv()).await
        else {
            panic!("{reason}: no input lock update");
        };
        assert_eq!(snapshot.get(&self.display).copied(), expected, "{reason}");
        assert_eq!(self.code(), expected, "{reason}: live lock");
        assert_eq!(self.persisted(), expected, "{reason}: persisted lock");
    }
}

async fn publish(port: u16, topic: &str, payloads: &[&str]) {
    let (client, mut events) =
        AsyncClient::new(MqttOptions::new(unique_topic(), "127.0.0.1", port), 4);
    timeout(DEADLINE, async {
        for payload in payloads {
            client
                .publish(topic, QoS::AtLeastOnce, true, *payload)
                .await
                .unwrap();
            loop {
                if matches!(
                    events.poll().await.unwrap(),
                    Event::Incoming(Packet::PubAck(_))
                ) {
                    break;
                }
            }
        }
    })
    .await
    .expect("broker must acknowledge the fixture publications");
}

async fn broker_relay(port: u16) -> (u16, JoinHandle<io::Result<()>>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let relay_port = listener.local_addr().unwrap().port();
    let relay = tokio::spawn(async move {
        let (mut downstream, _) = listener.accept().await?;
        let mut upstream = TcpStream::connect(("127.0.0.1", port)).await?;
        tokio::io::copy_bidirectional(&mut downstream, &mut upstream).await?;
        Ok(())
    });
    (relay_port, relay)
}

#[ignore = "requires broker: DORMANT_TEST_MQTT=1"]
#[tokio::test]
async fn retained_lock_overrides_startup_state_and_survives_outage() {
    let Some(port) = mqtt_port() else { return };
    let topic = unique_topic();
    publish(port, &topic, &["16"]).await;
    let b = LockClient::new(port, &topic);
    let mut online = b.start();
    b.expect_update(
        &mut online,
        Some(16),
        "B must subscribe before A sets its lock",
    )
    .await;

    let a = LockClient::new(port, &topic);
    let _a = a.start();
    a.set(LockRequest::Lock(Some(15)));
    b.expect_update(&mut online, Some(15), "online B must see A's lock")
        .await;

    let (relay_port, relay) = broker_relay(port).await;
    let late_b = LockClient::new(relay_port, &topic);
    assert_eq!(late_b.code(), Some(16), "config supplies the default");
    late_b.set(LockRequest::Unlock);
    let late_b = LockClient {
        locks: Arc::new(InputLocks::load(late_b.dir.path())),
        ..late_b
    };
    assert_eq!(late_b.code(), None, "persisted unlock overrides config");
    let mut late = late_b.start();
    late_b
        .expect_update(
            &mut late,
            Some(15),
            "late B must see A's retained lock over disk and config",
        )
        .await;

    // Cut only this client's TCP path to the real broker.
    relay.abort();
    assert!(relay.await.unwrap_err().is_cancelled());
    let log = timeout(DEADLINE, late.logs.recv()).await.unwrap().unwrap();
    assert!(
        log.contains("input_lock_mqtt_unavailable"),
        "outage must be logged: {log}"
    );
    assert!(
        log.contains("keeping the last known input lock"),
        "outage log must explain retention: {log}"
    );
    assert_eq!(late_b.code(), Some(15), "outage must keep the live lock");
    assert_eq!(
        late_b.persisted(),
        Some(15),
        "outage must keep the persisted lock"
    );
    assert!(
        late.updates.try_recv().is_err(),
        "outage must not emit a lock change"
    );

    a.set(LockRequest::Unlock);
    b.expect_update(&mut online, None, "online B must see A's unlock")
        .await;
}

#[ignore = "requires broker: DORMANT_TEST_MQTT=1"]
#[tokio::test]
async fn malformed_lock_payload_is_logged_without_changing_the_lock() {
    let Some(port) = mqtt_port() else { return };
    let topic = unique_topic();
    publish(port, &topic, &["15"]).await;
    let b = LockClient::new(port, &topic);
    let mut worker = b.start();
    b.expect_update(&mut worker, Some(15), "B must start with a retained lock")
        .await;

    // The valid payload follows the malformed payload on the same connection.
    publish(port, &topic, &["invalid", "16"]).await;
    b.expect_update(&mut worker, Some(16), "malformed payload must not unlock B")
        .await;
    assert!(
        worker
            .logs
            .try_recv()
            .is_ok_and(|log| log.contains("input_lock_payload_invalid")),
        "malformed lock payload must be logged"
    );
}
