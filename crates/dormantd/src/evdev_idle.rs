//! Linux evdev-backed filtered activity source.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::filtered_activity::{
    DeviceMatcher, FilteredActivity, FilteredActivityTx, FilteredInputSource,
};

/// Filtered Linux input source backed by readable `/dev/input/event*` nodes.
pub struct EvdevIdleSource {
    matcher: DeviceMatcher,
    scan_interval: Duration,
}

impl EvdevIdleSource {
    /// Build an evdev source using the activity poll interval for hotplug scans.
    #[must_use]
    pub fn new(matcher: DeviceMatcher, scan_interval: Duration) -> Self {
        Self {
            matcher,
            scan_interval,
        }
    }

    fn open_accepted(&self) -> Vec<OpenedDevice> {
        #[cfg(test)]
        if let Ok(devices) = tests::DEVICES.try_with(|devices| devices.lock().unwrap().take()) {
            return devices
                .unwrap_or_default()
                .into_iter()
                .filter(|(name, events, _)| !reject_device(&self.matcher, name, events))
                .map(|(_, _, device)| device)
                .collect();
        }
        evdev::enumerate()
            .filter_map(|(path, device)| {
                let name = device.name().unwrap_or("_unnamed_");
                if reject_device(&self.matcher, name, device.supported_events()) {
                    return None;
                }
                match device.into_event_stream() {
                    Ok(stream) => Some(OpenedDevice {
                        path,
                        stream: evdev_stream(stream),
                    }),
                    Err(error) => {
                        tracing::debug!(
                            event = "input_filter_device_open_failed",
                            path = %path.display(),
                            error = %error,
                        );
                        None
                    }
                }
            })
            .collect()
    }
}

#[async_trait::async_trait]
impl FilteredInputSource for EvdevIdleSource {
    async fn start(
        &self,
        activity_tx: FilteredActivityTx,
        cancel: CancellationToken,
    ) -> Result<JoinHandle<Result<()>>> {
        let devices = self.open_accepted();
        if devices.is_empty() {
            bail!("no readable non-ignored evdev activity devices");
        }

        let now = Instant::now();
        activity_tx.send_replace(FilteredActivity {
            last_activity: Some(now),
            observed_at: now,
            available: true,
            edge_seq: 0,
        });
        let matcher = self.matcher.clone();
        let scan_interval = self.scan_interval;
        let scan = hotplug_scan(matcher);
        Ok(tokio::spawn(async move {
            run_readers(scan, scan_interval, devices, Some(activity_tx), cancel).await
        }))
    }

    async fn probe(&self, cancel: CancellationToken) -> Result<()> {
        let devices = self.open_accepted();
        if devices.is_empty() {
            bail!("no readable non-ignored evdev activity devices");
        }
        run_readers(
            hotplug_scan(self.matcher.clone()),
            self.scan_interval,
            devices,
            None,
            cancel,
        )
        .await
    }
}

struct OpenedDevice {
    path: PathBuf,
    stream: InputStream,
}

enum InputStream {
    #[cfg(not(test))]
    Evdev(evdev::EventStream),
    #[cfg(test)]
    Evdev(Box<evdev::EventStream>),
    #[cfg(test)]
    Fake(mpsc::Receiver<evdev::EventType>),
}

fn evdev_stream(stream: evdev::EventStream) -> InputStream {
    #[cfg(test)]
    let stream = Box::new(stream);
    InputStream::Evdev(stream)
}

impl InputStream {
    async fn next_event_type(&mut self) -> std::io::Result<evdev::EventType> {
        match self {
            Self::Evdev(stream) => stream.next_event().await.map(|event| event.event_type()),
            #[cfg(test)]
            Self::Fake(rx) => rx
                .recv()
                .await
                .ok_or(std::io::ErrorKind::UnexpectedEof.into()),
        }
    }
}

fn reject_device(
    matcher: &DeviceMatcher,
    name: &str,
    events: &evdev::AttributeSetRef<evdev::EventType>,
) -> bool {
    matcher.is_ignored(name) || !is_activity_device(events)
}

fn hotplug_scan(matcher: DeviceMatcher) -> impl Fn() -> Option<HashMap<PathBuf, InputStream>> {
    #[cfg(test)]
    let fake_scan = tests::DEVICES.try_with(|_| ()).is_ok();
    move || {
        #[cfg(test)]
        if fake_scan {
            return None;
        }
        Some(
            evdev::enumerate()
                .filter_map(|(path, device)| {
                    let name = device.name().unwrap_or("_unnamed_");
                    if reject_device(&matcher, name, device.supported_events()) {
                        return None;
                    }
                    device
                        .into_event_stream()
                        .ok()
                        .map(|stream| (path, evdev_stream(stream)))
                })
                .collect(),
        )
    }
}

struct ReaderTask {
    cancel: CancellationToken,
    handle: JoinHandle<()>,
}

enum ReaderMessage {
    Activity(PathBuf),
    Failed(PathBuf, std::io::Error),
}

const READER_QUEUE_CAPACITY: usize = 64;

#[allow(
    clippy::too_many_lines,
    reason = "one select loop owns reader fan-in, hotplug reconciliation, and cancellation"
)]
async fn run_readers(
    hotplug_scan: impl Fn() -> Option<HashMap<PathBuf, InputStream>>,
    scan_interval: Duration,
    initial: Vec<OpenedDevice>,
    activity_tx: Option<FilteredActivityTx>,
    cancel: CancellationToken,
) -> Result<()> {
    let (message_tx, mut message_rx) = mpsc::channel(READER_QUEUE_CAPACITY);
    let mut readers = HashMap::new();
    for device in initial {
        insert_reader(&mut readers, device, &message_tx, &cancel);
    }

    let mut activity = FilteredActivity {
        last_activity: Some(Instant::now()),
        observed_at: Instant::now(),
        available: true,
        edge_seq: 0,
    };
    let mut scan = tokio::time::interval(scan_interval);
    scan.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            () = cancel.cancelled() => {
                stop_readers(readers).await;
                return Err(anyhow!("evdev reader cancelled"));
            }
            message = message_rx.recv() => {
                match message {
                    Some(ReaderMessage::Activity(path)) => {
                        if !readers.contains_key(&path) {
                            continue;
                        }
                        let now = Instant::now();
                        activity.last_activity = Some(now);
                        activity.observed_at = now;
                        activity.edge_seq = activity.edge_seq.saturating_add(1);
                        if let Some(tx) = &activity_tx {
                            tx.send_replace(activity.clone());
                        } else {
                            stop_readers(readers).await;
                            return Ok(());
                        }
                    }
                    Some(ReaderMessage::Failed(path, error)) => {
                        if let Some(reader) = readers.remove(&path) {
                            reader.cancel.cancel();
                            let _ = reader.handle.await;
                        }
                        tracing::debug!(
                            event = "input_filter_device_read_failed",
                            path = %path.display(),
                            error = %error,
                        );
                        if readers.is_empty() {
                            publish_unavailable(activity_tx.as_ref(), activity.edge_seq);
                            bail!("last readable non-ignored evdev device failed: {error}");
                        }
                    }
                    None => {
                        publish_unavailable(activity_tx.as_ref(), activity.edge_seq);
                        bail!("evdev reader fan-in closed");
                    }
                }
            }
            _ = scan.tick() => {
                let Some(opened) = hotplug_scan() else { continue };
                let current_paths: HashSet<PathBuf> = opened.keys().cloned().collect();
                let removed: Vec<PathBuf> = readers
                    .keys()
                    .filter(|path| !current_paths.contains(*path))
                    .cloned()
                    .collect();
                for path in removed {
                    if let Some(reader) = readers.remove(&path) {
                        reader.cancel.cancel();
                        let _ = reader.handle.await;
                    }
                }
                for (path, stream) in opened {
                    if !readers.contains_key(&path) {
                        insert_reader(
                            &mut readers,
                            OpenedDevice { path, stream },
                            &message_tx,
                            &cancel,
                        );
                    }
                }
                if readers.is_empty() {
                    publish_unavailable(activity_tx.as_ref(), activity.edge_seq);
                    bail!("no readable non-ignored evdev activity devices remain");
                }
                activity.observed_at = Instant::now();
                if let Some(tx) = &activity_tx {
                    tx.send_replace(activity.clone());
                }
            }
        }
    }
}

fn insert_reader(
    readers: &mut HashMap<PathBuf, ReaderTask>,
    device: OpenedDevice,
    message_tx: &mpsc::Sender<ReaderMessage>,
    parent_cancel: &CancellationToken,
) {
    let path = device.path;
    let mut stream = device.stream;
    let cancel = parent_cancel.child_token();
    let run_cancel = cancel.clone();
    let tx = message_tx.clone();
    let task_path = path.clone();
    let handle = tokio::spawn(async move {
        loop {
            let message = tokio::select! {
                () = run_cancel.cancelled() => return,
                event = stream.next_event_type() => match event {
                    Ok(event) if is_activity_event_type(event) => {
                        ReaderMessage::Activity(task_path.clone())
                    }
                    Ok(_) => continue,
                    Err(error) => ReaderMessage::Failed(task_path.clone(), error),
                }
            };
            let failed = matches!(message, ReaderMessage::Failed(..));
            // The supervisor can join this reader without taking more messages.
            tokio::select! {
                biased;
                () = run_cancel.cancelled() => return,
                result = tx.send(message) => if failed || result.is_err() {
                    return;
                }
            }
        }
    });
    readers.insert(path, ReaderTask { cancel, handle });
}

async fn stop_readers(readers: HashMap<PathBuf, ReaderTask>) {
    for reader in readers.values() {
        reader.cancel.cancel();
    }
    for (_, reader) in readers {
        let _ = reader.handle.await;
    }
}

fn publish_unavailable(tx: Option<&FilteredActivityTx>, edge_seq: u64) {
    if let Some(tx) = tx {
        tx.send_replace(FilteredActivity {
            edge_seq,
            ..FilteredActivity::unavailable()
        });
    }
}

fn is_activity_device(events: &evdev::AttributeSetRef<evdev::EventType>) -> bool {
    events.contains(evdev::EventType::KEY)
        || events.contains(evdev::EventType::RELATIVE)
        || events.contains(evdev::EventType::ABSOLUTE)
}

fn is_activity_event_type(event_type: evdev::EventType) -> bool {
    event_type != evdev::EventType::SYNCHRONIZATION
}

#[cfg(test)]
mod tests {
    use super::*;

    type FakeDevice = (String, evdev::AttributeSet<evdev::EventType>, OpenedDevice);
    tokio::task_local! {
        pub(super) static DEVICES: std::sync::Mutex<Option<Vec<FakeDevice>>>;
    }

    const DEADLINE: Duration = Duration::from_secs(2);

    fn fake_device(
        name: &str,
        event: evdev::EventType,
    ) -> (FakeDevice, mpsc::Sender<evdev::EventType>) {
        let (tx, rx) = mpsc::channel(4);
        let mut events = evdev::AttributeSet::new();
        events.insert(event);
        (
            (
                name.to_owned(),
                events,
                OpenedDevice {
                    path: name.into(),
                    stream: InputStream::Fake(rx),
                },
            ),
            tx,
        )
    }

    #[tokio::test]
    async fn device_filter_keeps_only_accepted_input_readers() {
        let (keyboard, key_tx) = fake_device("keyboard", evdev::EventType::KEY);
        let (jiggler, ignored_tx) = fake_device("jiggler", evdev::EventType::RELATIVE);
        let (leds, leds_tx) = fake_device("leds", evdev::EventType::LED);
        let source = EvdevIdleSource::new(DeviceMatcher::compile(&["jiggler"]).unwrap(), DEADLINE);
        let opened = DEVICES
            .scope(
                std::sync::Mutex::new(Some(vec![keyboard, jiggler, leds])),
                async { source.open_accepted() },
            )
            .await;
        assert_eq!(
            opened
                .iter()
                .map(|device| device.path.as_path())
                .collect::<Vec<_>>(),
            [std::path::Path::new("keyboard")],
            "enumeration must retain only the accepted input device"
        );
        assert!(!key_tx.is_closed());
        assert!(ignored_tx.is_closed() && leds_tx.is_closed());
    }

    #[tokio::test]
    async fn evdev_probe_waits_for_real_input_then_stops_all_readers() {
        let (keyboard, keys) = fake_device("keyboard", evdev::EventType::KEY);
        let (mouse, mouse_events) = fake_device("mouse", evdev::EventType::RELATIVE);
        let source = EvdevIdleSource::new(DeviceMatcher::compile::<&str>(&[]).unwrap(), DEADLINE);
        let probe = DEVICES.scope(
            std::sync::Mutex::new(Some(vec![keyboard, mouse])),
            source.probe(CancellationToken::new()),
        );
        tokio::pin!(probe);
        keys.send(evdev::EventType::SYNCHRONIZATION).await.unwrap();
        assert!(
            futures_util::poll!(&mut probe).is_pending(),
            "evdev recovery must wait for an accepted input event"
        );
        keys.send(evdev::EventType::KEY)
            .await
            .expect("evdev recovery must observe input from the accepted reader");
        tokio::time::timeout(DEADLINE, &mut probe)
            .await
            .expect("evdev recovery must observe input from the accepted reader")
            .unwrap();
        assert!(
            mouse_events.is_closed(),
            "a successful probe must stop every evdev reader"
        );
    }

    #[tokio::test]
    async fn evdev_readers_stop_with_full_fan_in_queue() {
        let ((_, _, keyboard), keys) = fake_device("keyboard", evdev::EventType::KEY);
        let ((_, _, mouse), mouse_events) = fake_device("mouse", evdev::EventType::RELATIVE);
        let cancel = CancellationToken::new();
        let readers = run_readers(
            || None,
            DEADLINE,
            vec![keyboard, mouse],
            None,
            cancel.clone(),
        );
        tokio::pin!(readers);
        assert!(futures_util::poll!(&mut readers).is_pending());

        tokio::time::timeout(DEADLINE, async {
            for _ in 0..=READER_QUEUE_CAPACITY {
                keys.send(evdev::EventType::KEY).await.unwrap();
            }
            drop(keys.reserve_many(keys.max_capacity()).await.unwrap());
            mouse_events.send(evdev::EventType::RELATIVE).await.unwrap();
            drop(
                mouse_events
                    .reserve_many(mouse_events.max_capacity())
                    .await
                    .unwrap(),
            );
        })
        .await
        .expect("both readers must consume input while fan-in is paused");

        // The probe can take one message before it stops. Block two readers.
        cancel.cancel();
        let _ = tokio::time::timeout(DEADLINE, &mut readers)
            .await
            .expect("evdev readers must stop even when the fan-in queue is full");
        assert!(keys.is_closed() && mouse_events.is_closed());
    }

    #[test]
    fn each_input_capability_is_sufficient_for_evdev_activity() {
        for (event, expected) in [
            (evdev::EventType::KEY, true),
            (evdev::EventType::RELATIVE, true),
            (evdev::EventType::ABSOLUTE, true),
            (evdev::EventType::SYNCHRONIZATION, false),
        ] {
            let mut events = evdev::AttributeSet::new();
            events.insert(event);
            assert_eq!(
                is_activity_device(&events),
                expected,
                "evdev capability {event:?} must match the permitted input types"
            );
        }
    }

    #[test]
    fn loss_of_evdev_devices_preserves_the_last_edge_sequence() {
        let now = std::time::Instant::now();
        let (tx, rx) = tokio::sync::watch::channel(FilteredActivity {
            last_activity: Some(now),
            observed_at: now,
            available: true,
            edge_seq: 8,
        });
        publish_unavailable(Some(&tx), 8);
        let unavailable = rx.borrow();
        assert!(
            !unavailable.available,
            "loss of the last evdev device invalidates the observation"
        );
        assert_eq!(unavailable.last_activity, None);
        assert_eq!(
            unavailable.edge_seq, 8,
            "device loss is not an activity edge and must not reset the sequence"
        );
    }

    #[test]
    fn synchronization_frames_do_not_create_activity_edges() {
        assert!(!is_activity_event_type(evdev::EventType::SYNCHRONIZATION));
        assert!(is_activity_event_type(evdev::EventType::KEY));
        assert!(is_activity_event_type(evdev::EventType::RELATIVE));
    }
}
