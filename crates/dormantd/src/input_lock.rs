//! Persistent shared-display input locks and retained MQTT synchronization.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use dormant_core::config::{Config, Credentials, DisplayScope};
use dormant_core::rules::ControlMsg;
use dormant_core::types::DisplayId;
use rumqttc::{AsyncClient, Event, MqttOptions, Packet, QoS};
use tokio::sync::{Notify, mpsc, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::idle_observation::IdleObservationRx;

const FILE: &str = "input-locks.json";
const ACTIVITY_POLL: Duration = Duration::from_secs(1);
type Overrides = BTreeMap<String, Option<u8>>;

pub(crate) fn spawn_activity_source(
    cfg: &Config,
    guard: crate::macos_idle::MacosIdleGuardConfig,
    tx: crate::idle_observation::IdleObservationTx,
    cancel: CancellationToken,
) -> Option<tokio::task::JoinHandle<()>> {
    let source = crate::idle_source::create_source(
        cfg.daemon.idle_source,
        vec![crate::idle_source::ActivityRule {
            rule: dormant_core::types::RuleId(crate::idle_source::INPUT_LOCK_ACTIVITY_RULE.into()),
            idle_threshold: ACTIVITY_POLL,
            blank_when_idle: false,
        }],
        ACTIVITY_POLL,
        cfg.daemon.idle_time_unit,
        guard,
        Some(tx),
    )?;
    let (ctl, mut ignored) = mpsc::channel(4);
    Some(tokio::spawn(async move {
        tokio::select! {
            () = source.run(ctl, cancel.clone()) => {},
            () = async { while ignored.recv().await.is_some() {} } => {},
        }
    }))
}

#[derive(Default)]
struct Values {
    overrides: Overrides,
    pending: BTreeMap<String, (String, Option<u8>)>,
}

#[derive(Default)]
pub(crate) struct InputLocks {
    dir: Option<PathBuf>,
    values: Mutex<Values>,
    activity: Mutex<Option<IdleObservationRx>>,
    outgoing: Notify,
    pulls: Mutex<BTreeMap<DisplayId, usize>>,
    wakes: Mutex<BTreeMap<DisplayId, Instant>>,
    observations: Mutex<BTreeMap<DisplayId, Observation>>,
}

#[derive(Default)]
struct Observation {
    off_code: Option<u8>,
    off_count: u32,
    confirmed: Option<Instant>,
    refused: Option<Instant>,
    last_attempt: Option<Instant>,
    consumed: Option<Instant>,
    logged_no_source: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum LockRequest {
    Lock(Option<u8>),
    Unlock,
}

pub(crate) struct OperatorPull<'a> {
    locks: &'a InputLocks,
    display: DisplayId,
}

impl Drop for OperatorPull<'_> {
    fn drop(&mut self) {
        let mut pulls = self.locks.pulls();
        if let Some(count) = pulls.get_mut(&self.display) {
            *count -= 1;
            if *count == 0 {
                pulls.remove(&self.display);
            }
        }
    }
}

impl InputLocks {
    pub(crate) fn load(dir: &Path) -> Self {
        let overrides = match std::fs::read(dir.join(FILE)) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(std::io::Error::other),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Overrides::new()),
            Err(error) => Err(error),
        }
        .unwrap_or_else(|error| {
            tracing::warn!(event = "input_lock_load_failed", %error);
            Overrides::new()
        });
        Self {
            dir: Some(dir.to_path_buf()),
            values: Mutex::new(Values {
                overrides,
                ..Values::default()
            }),
            ..Self::default()
        }
    }

    fn values(&self) -> MutexGuard<'_, Values> {
        self.values
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn code(&self, cfg: &Config, display: &DisplayId) -> Option<u8> {
        let dc = cfg.displays.get(&display.0)?;
        self.values()
            .overrides
            .get(&display.0)
            .copied()
            .filter(|candidate| candidate.is_none_or(|code| dc.accepts_input_lock(code)))
            .unwrap_or(dc.input_lock)
    }

    fn pulls(&self) -> MutexGuard<'_, BTreeMap<DisplayId, usize>> {
        self.pulls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn begin_operator_pull(&self, display: &DisplayId) -> OperatorPull<'_> {
        *self.pulls().entry(display.clone()).or_default() += 1;
        OperatorPull {
            locks: self,
            display: display.clone(),
        }
    }

    pub(crate) fn operator_pull_active(&self, display: &DisplayId) -> bool {
        self.pulls().contains_key(display)
    }

    #[cfg(feature = "render")]
    pub(crate) fn record_input_wake(&self, display: &DisplayId) {
        self.wakes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(display.clone(), Instant::now());
    }

    pub(crate) fn last_input_wake(&self, display: &DisplayId) -> Option<Instant> {
        self.wakes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(display)
            .copied()
    }

    fn observations(&self) -> MutexGuard<'_, BTreeMap<DisplayId, Observation>> {
        self.observations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn clear_loss(&self, display: &DisplayId) {
        if let Some(entry) = self.observations().get_mut(display) {
            entry.off_code = None;
            entry.off_count = 0;
            entry.confirmed = None;
            entry.logged_no_source = false;
        }
    }

    pub(crate) fn clear_refusal(&self, display: &DisplayId) {
        if let Some(entry) = self.observations().get_mut(display) {
            entry.refused = None;
        }
    }

    pub(crate) fn refuse_arrival(&self, display: &DisplayId, now: Instant) {
        self.observations()
            .entry(display.clone())
            .or_default()
            .refused = Some(now);
    }

    pub(crate) fn wake_after_refusal(&self, display: &DisplayId, now: Instant) -> bool {
        let Some(activity) = self
            .activity()
            .filter(|sample| sample.available)
            .and_then(|sample| sample.last_activity)
            .map(Instant::from_std)
        else {
            return false;
        };
        let mut observations = self.observations();
        if let Some(entry) = observations.get_mut(display)
            && entry
                .refused
                .is_some_and(|at| at < activity && activity <= now)
        {
            entry.refused = None;
            return true;
        }
        false
    }

    pub(crate) fn should_reclaim(
        &self,
        cfg: &Config,
        display: &DisplayId,
        peer_code: u8,
        confirmed_loss: bool,
        now: Instant,
    ) -> bool {
        let idle = self.activity().filter(|sample| sample.available);
        let wake = self.last_input_wake(display);
        let activity = idle
            .as_ref()
            .and_then(|sample| sample.last_activity)
            .map(Instant::from_std)
            .max(wake);
        let mut observations = self.observations();
        let entry = observations.entry(display.clone()).or_default();
        if entry.off_code != Some(peer_code) {
            entry.off_code = Some(peer_code);
            entry.off_count = 0;
            entry.confirmed = None;
            entry.logged_no_source = false;
        }
        entry.off_count = entry.off_count.saturating_add(1);
        if !confirmed_loss && entry.off_count < cfg.coordination.loss_confirmations {
            return false;
        }
        let confirmed = *entry.confirmed.get_or_insert(now);
        if idle.is_none() && wake.is_none_or(|at| at <= confirmed) && !entry.logged_no_source {
            entry.logged_no_source = true;
            let display_id = display;
            tracing::info!(event = "input_lock_no_activity_source", display = %display_id);
        }
        if let Some(at) = activity
            && confirmed < at
            && at <= now
            && entry.consumed.is_none_or(|last| last < at)
            && entry
                .last_attempt
                .is_none_or(|last| now.duration_since(last) >= cfg.coordination.input_lock_retry)
        {
            entry.consumed = Some(at);
            entry.last_attempt = Some(now);
            return true;
        }
        false
    }

    pub(crate) fn snapshot(&self, cfg: &Config) -> BTreeMap<DisplayId, u8> {
        cfg.displays
            .keys()
            .filter_map(|name| {
                let display = DisplayId(name.clone());
                self.code(cfg, &display).map(|code| (display, code))
            })
            .collect()
    }

    pub(crate) fn defaults(cfg: &Config) -> BTreeMap<DisplayId, u8> {
        cfg.displays
            .iter()
            .filter_map(|(name, dc)| {
                (dc.scope == DisplayScope::Shared)
                    .then(|| dc.input_lock.or(dc.shared_input_code))
                    .flatten()
                    .map(|code| (DisplayId(name.clone()), code))
            })
            .collect()
    }

    pub(crate) fn set_activity_source(&self, rx: IdleObservationRx) {
        *self
            .activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(rx);
    }

    pub(crate) fn activity(&self) -> Option<crate::idle_observation::IdleObservation> {
        self.activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .filter(|rx| rx.has_changed().is_ok())
            .map(|rx| rx.borrow().clone())
    }

    pub(crate) fn set(
        &self,
        cfg: &Config,
        display: &DisplayId,
        request: LockRequest,
    ) -> Result<(), String> {
        let dc = cfg
            .displays
            .get(&display.0)
            .filter(|dc| dc.scope == DisplayScope::Shared)
            .ok_or_else(|| format!("display {display} is not shared"))?;
        let code = match request {
            LockRequest::Unlock => None,
            LockRequest::Lock(code) => Some(
                code.or(dc.input_lock)
                    .or(dc.shared_input_code)
                    .filter(|code| dc.accepts_input_lock(*code))
                    .ok_or_else(|| {
                        format!(
                            "display {display}: input lock must use a configured input read code"
                        )
                    })?,
            ),
        };
        let mut values = self.values();
        let mut overrides = values.overrides.clone();
        overrides.insert(display.0.clone(), code);
        self.persist(&overrides)
            .map_err(|error| format!("save input lock: {error}"))?;
        values.overrides = overrides;
        if let Some(topic) = &dc.input_lock_topic {
            values
                .pending
                .insert(topic.clone(), (display.0.clone(), code));
            self.outgoing.notify_one();
        }
        Ok(())
    }

    fn persist(&self, values: &Overrides) -> std::io::Result<()> {
        self.dir.as_ref().map_or(Ok(()), |dir| {
            crate::boot_guard::write_atomic_json(dir, FILE, values)
        })
    }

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
            loop {
                if let Err(error) = mqtt_session(&locks, &cfg, &topics, &ctl, opts.clone()).await {
                    tracing::warn!(event = "input_lock_mqtt_unavailable", %error, "keeping the last known input lock");
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        };
        tokio::select! {
            () = cancel.cancelled() => return,
            result = config.changed() => if result.is_err() { return; },
            result = creds.changed() => if result.is_err() { return; },
            () = sync => tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(Duration::from_secs(5)) => {},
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
mod mqtt_integration;

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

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

    pub(super) fn log_capture() -> (impl tracing::Subscriber, mpsc::UnboundedReceiver<String>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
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
