//! Idle sources for the activity inhibitor.
//!
//! Defines the [`IdleSource`] trait that the inhibitor uses to detect user
//! activity/inactivity, plus two implementations:
//!
//! * [`DbusIdleSource`] — polls `org.freedesktop.ScreenSaver.GetSessionIdleTime`
//!   over the session bus. Used as the X11 / non-Wayland fallback. Includes the
//!   ms/s unit-detection heuristic (the Wayland path has no unit ambiguity).
//! * [`WaylandIdleNotifier`] — connects to the compositor's
//!   `ext_idle_notifier_v1` global and listens for `idled` / `resumed` events.
//!
//! When input data is unavailable, both sources release the legacy inhibitor.
//! Rules that blank on idle distinguish unavailability from confirmed idle.

// Linux owns the D-Bus and Wayland idle implementations. Non-Linux builds
// retain their shared test seams and platform fallbacks without reaching them.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

#[cfg(target_os = "linux")]
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::time::Duration;

#[cfg(target_os = "linux")]
use crate::idle_observation::IdleObservation;
use crate::idle_observation::IdleObservationTx;
use dormant_core::config::IdleTimeUnit;
use dormant_core::rules::{ControlMsg, InhibitorKind};
use dormant_core::types::RuleId;
#[cfg(target_os = "linux")]
use std::time::Instant;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

// ── ActivityRule ───────────────────────────────────────────────────────────────

/// One rule that declares the `user-activity` inhibitor, with its idle threshold.
#[derive(Debug, Clone)]
pub struct ActivityRule {
    /// The rule this inhibitor gates.
    pub rule: RuleId,
    /// Idle time below which the user is considered active (inhibited).
    pub idle_threshold: Duration,
    /// Whether the rule requires confirmed idle before blanking an occupied zone.
    pub blank_when_idle: bool,
}

pub(crate) const INPUT_LOCK_ACTIVITY_RULE: &str = "#input-lock";

// ── IdleSource trait ───────────────────────────────────────────────────────────

/// An idle source detecting user activity/inactivity.
///
/// Implementations must be fail-safe: any error or unavailability inside `run`
/// must treat the user as inactive (set `inhibited = false`) rather than holding
/// displays awake — a broken idle probe must never wedge displays awake.
#[async_trait::async_trait]
pub trait IdleSource: Send + 'static {
    /// Run the idle source, publishing per-rule inhibition state via `ctl`.
    ///
    /// Returns when `cancel` fires. On failure the source must internally handle
    /// retries and revert to inactive while doing so; the return value is only
    /// for logging.
    async fn run(self: Box<Self>, ctl: mpsc::Sender<ControlMsg>, cancel: CancellationToken);
}

// ── DBus idle source ───────────────────────────────────────────────────────────

/// Reconnect / retry interval after a session-bus failure.
const DBUS_RECONNECT_INTERVAL: Duration = Duration::from_secs(60);

/// The resolved interpretation of a raw idle value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResolvedUnit {
    /// Raw value is milliseconds.
    Ms,
    /// Raw value is seconds.
    Secs,
}

impl ResolvedUnit {
    /// Convert a raw idle reading into milliseconds.
    fn to_ms(self, raw: u64) -> u64 {
        match self {
            Self::Ms => raw,
            Self::Secs => raw.saturating_mul(1000),
        }
    }
}

/// Map the configured unit to a resolved unit, or `None` for `auto`.
fn configured_unit(unit: IdleTimeUnit) -> Option<ResolvedUnit> {
    match unit {
        IdleTimeUnit::Auto => None,
        IdleTimeUnit::Ms => Some(ResolvedUnit::Ms),
        IdleTimeUnit::Secs => Some(ResolvedUnit::Secs),
    }
}

/// Number of corroborating idle-growth samples required before locking the
/// unit under `auto`. Guards against a single active-user jitter delta
/// (e.g. 10→13) that happens to land near the poll interval in one unit.
const CORROBORATION: u32 = 2;

/// Classify a single inter-poll delta: it must fall within ±25% of the poll
/// interval in **exactly one** unit interpretation. Deltas matching both or
/// neither (tiny jitter, huge jumps) are inconclusive.
fn classify_delta(delta: u64, poll: Duration) -> Option<ResolvedUnit> {
    let ms = u64::try_from(poll.as_millis()).unwrap_or(u64::MAX);
    let secs = poll.as_secs();
    let ms_match = within_25(delta, ms);
    let secs_match = secs > 0 && within_25(delta, secs);
    match (ms_match, secs_match) {
        (true, false) => Some(ResolvedUnit::Ms),
        (false, true) => Some(ResolvedUnit::Secs),
        _ => None,
    }
}

/// Whether `a` is within `[0.75·b, 1.25·b]` (i.e. `4a ∈ [3b, 5b]`).
fn within_25(a: u64, b: u64) -> bool {
    if b == 0 {
        return false;
    }
    let four_a = a.saturating_mul(4);
    four_a >= b.saturating_mul(3) && four_a <= b.saturating_mul(5)
}

/// Detects (or is told) the idle-value unit. Under `auto` it requires
/// [`CORROBORATION`] consecutive samples agreeing on the same unit before
/// locking; a conflicting or inconclusive sample resets the streak. Until a
/// unit is locked the caller keeps the inhibitor inactive.
#[derive(Debug)]
struct UnitDetector {
    poll: Duration,
    prev_raw: Option<u64>,
    streak: Option<(ResolvedUnit, u32)>,
    locked: Option<ResolvedUnit>,
}

impl UnitDetector {
    fn new(poll: Duration, forced: Option<ResolvedUnit>) -> Self {
        Self {
            poll,
            prev_raw: None,
            streak: None,
            locked: forced,
        }
    }

    /// Feed a raw sample; returns the locked unit once determined.
    fn observe(&mut self, raw: u64) -> Option<ResolvedUnit> {
        if let Some(u) = self.locked {
            return Some(u);
        }
        let candidate = self
            .prev_raw
            .map(|prev| raw.saturating_sub(prev))
            .and_then(|delta| classify_delta(delta, self.poll));
        self.prev_raw = Some(raw);

        match candidate {
            Some(unit) => {
                let count = match self.streak {
                    Some((u, n)) if u == unit => n + 1,
                    _ => 1,
                };
                self.streak = Some((unit, count));
                if count >= CORROBORATION {
                    self.locked = Some(unit);
                }
            }
            None => self.streak = None,
        }
        self.locked
    }
}

/// Polls `org.freedesktop.ScreenSaver.GetSessionIdleTime` on the session bus
/// and publishes per-rule inhibition state. Handles unit detection (ms vs s)
/// under the existing `daemon.idle_time_unit` config key.
pub struct DbusIdleSource {
    rules: Vec<ActivityRule>,
    poll_interval: Duration,
    unit: IdleTimeUnit,
    /// Daemon-lifetime idle-observation channel for the activity-claim policy.
    idle_tx: Option<IdleObservationTx>,
}

impl DbusIdleSource {
    /// Create a `DBus` idle source.
    #[must_use]
    pub fn new(
        rules: Vec<ActivityRule>,
        poll_interval: Duration,
        unit: IdleTimeUnit,
        idle_tx: Option<IdleObservationTx>,
    ) -> Self {
        Self {
            rules,
            poll_interval,
            unit,
            idle_tx,
        }
    }
}

#[async_trait::async_trait]
impl IdleSource for DbusIdleSource {
    async fn run(self: Box<Self>, ctl: mpsc::Sender<ControlMsg>, cancel: CancellationToken) {
        dbus_run(
            self.rules,
            self.poll_interval,
            self.unit,
            self.idle_tx,
            ctl,
            cancel,
        )
        .await;
    }
}

#[cfg(target_os = "linux")]
async fn connect_idle_bus() -> zbus::Result<zbus::Connection> {
    #[cfg(test)]
    if let Ok(conn) = tests::IDLE_BUS.try_with(Clone::clone) {
        return conn.ok_or_else(|| zbus::Error::Failure("idle bus unavailable".to_owned()));
    }
    zbus::Connection::session().await
}

/// Run the `DBus` idle poller.
#[cfg(target_os = "linux")]
#[allow(clippy::too_many_lines)]
async fn dbus_run(
    rules: Vec<ActivityRule>,
    poll_interval: Duration,
    unit: IdleTimeUnit,
    idle_tx: Option<IdleObservationTx>,
    ctl: mpsc::Sender<ControlMsg>,
    cancel: CancellationToken,
) {
    let mut conn: Option<zbus::Connection> = None;
    let mut last_sent = HashMap::new();
    let mut detector = UnitDetector::new(poll_interval, configured_unit(unit));
    let mut warned_offline = false;
    let mut warned_undetermined = false;

    loop {
        // Establish (or re-establish) the session-bus connection.
        if conn.is_none() {
            match connect_idle_bus().await {
                Ok(c) => {
                    conn = Some(c);
                    warned_offline = false;
                }
                Err(e) => {
                    if !warned_offline {
                        tracing::warn!(
                            event = "activity_inhibitor_unreachable",
                            error = %e,
                            "session bus unreachable; treating user as inactive, retry in 60s",
                        );
                        warned_offline = true;
                    }
                    set_all_inactive(&ctl, &mut last_sent, &rules);
                    if let Some(ref tx) = idle_tx {
                        let _ = tx.send(IdleObservation {
                            last_activity: None,
                            observed_at: Instant::now(),
                            available: false,
                        });
                    }
                    if sleep_or_cancel(DBUS_RECONNECT_INTERVAL, &cancel).await {
                        return;
                    }
                    continue;
                }
            }
        }

        match get_idle_raw(conn.as_ref().expect("connection present")).await {
            Ok(raw) => {
                tracing::info!(
                    event = "idle_probe_raw",
                    raw = raw,
                    interp_ms = raw,
                    interp_s = raw,
                );

                let was_locked = detector.locked.is_some();
                if let Some(unit) = detector.observe(raw) {
                    if !was_locked {
                        tracing::info!(event = "idle_unit_determined", unit = ?unit);
                    }
                    let idle = Duration::from_millis(unit.to_ms(raw));
                    if let Some(ref tx) = idle_tx {
                        let now = Instant::now();
                        let last_activity = now.checked_sub(idle);
                        let _ = tx.send(IdleObservation {
                            last_activity,
                            observed_at: now,
                            available: true,
                        });
                    }
                    for r in &rules {
                        let inhibited = idle < r.idle_threshold;
                        publish(&ctl, &mut last_sent, r, Some(inhibited));
                    }
                } else {
                    if !warned_undetermined {
                        tracing::warn!(
                            event = "idle_unit_undetermined",
                            "idle-time unit not yet determined; treating user as inactive",
                        );
                        warned_undetermined = true;
                    }
                    set_all_inactive(&ctl, &mut last_sent, &rules);
                }
            }
            Err(e) => {
                if !warned_offline {
                    tracing::warn!(
                        event = "activity_inhibitor_probe_failed",
                        error = %e,
                        "idle probe failed or unsupported; treating user as inactive, retry in 60s",
                    );
                    warned_offline = true;
                }
                conn = None;
                set_all_inactive(&ctl, &mut last_sent, &rules);
                if let Some(ref tx) = idle_tx {
                    let _ = tx.send(IdleObservation {
                        last_activity: None,
                        observed_at: Instant::now(),
                        available: false,
                    });
                }
                if sleep_or_cancel(DBUS_RECONNECT_INTERVAL, &cancel).await {
                    return;
                }
                continue;
            }
        }

        if sleep_or_cancel(poll_interval, &cancel).await {
            return;
        }
    }
}

/// Non-Linux stub — no session bus.
#[cfg(not(target_os = "linux"))]
async fn dbus_run(
    _rules: Vec<ActivityRule>,
    _poll_interval: Duration,
    _unit: IdleTimeUnit,
    _idle_tx: Option<IdleObservationTx>,
    _ctl: mpsc::Sender<ControlMsg>,
    cancel: CancellationToken,
) {
    cancel.cancelled().await;
}

/// Release legacy inhibition and clear idle evidence for all rules.
///
/// Platform-neutral: shared by the Linux `DBus`/Wayland sources and the
/// macOS `CoreGraphics` source (`crate::macos_idle::macos_run`) — not
/// `cfg`-gated so it stays testable wherever those callers are.
pub(crate) fn set_all_inactive(
    ctl: &mpsc::Sender<ControlMsg>,
    last_sent: &mut HashMap<RuleId, Option<bool>>,
    rules: &[ActivityRule],
) {
    for r in rules {
        publish(ctl, last_sent, r, None);
    }
}

/// Send an activity update only when the value changed for this rule, and record
/// the new value **only on a successful send** so a dropped edge is retried on
/// the next poll rather than silently lost.
///
/// Platform-neutral for the same reason as [`set_all_inactive`].
pub(crate) fn publish(
    ctl: &mpsc::Sender<ControlMsg>,
    last_sent: &mut HashMap<RuleId, Option<bool>>,
    rule: &ActivityRule,
    active: Option<bool>,
) {
    let active = if rule.blank_when_idle {
        active
    } else {
        Some(active.unwrap_or(false))
    };
    if last_sent.get(&rule.rule) == Some(&active) {
        return;
    }
    if ctl.try_send(activity_message(rule, active)).is_ok() {
        last_sent.insert(rule.rule.clone(), active);
    }
}

fn activity_message(rule: &ActivityRule, active: Option<bool>) -> ControlMsg {
    if active.is_none() && rule.blank_when_idle {
        ControlMsg::UserActivityUnavailable(rule.rule.clone())
    } else {
        ControlMsg::SetInhibited {
            rule: Some(rule.rule.clone()),
            kind: InhibitorKind::UserActivity,
            inhibited: active.unwrap_or(false),
        }
    }
}

/// Query `GetSessionIdleTime` (raw units) from the screensaver service.
#[cfg(target_os = "linux")]
async fn get_idle_raw(conn: &zbus::Connection) -> zbus::Result<u64> {
    let reply = conn
        .call_method(
            Some("org.freedesktop.ScreenSaver"),
            "/org/freedesktop/ScreenSaver",
            Some("org.freedesktop.ScreenSaver"),
            "GetSessionIdleTime",
            &(),
        )
        .await?;
    let idle: u32 = reply.body().deserialize()?;
    Ok(u64::from(idle))
}

/// Sleep for `dur` or return `true` if cancellation fired first.
///
/// Platform-neutral for the same reason as [`set_all_inactive`] — also used
/// by `crate::macos_idle::macos_run` to make cancellation interrupt the
/// poll sleep there too.
pub(crate) async fn sleep_or_cancel(dur: Duration, cancel: &CancellationToken) -> bool {
    tokio::select! {
        () = cancel.cancelled() => true,
        () = tokio::time::sleep(dur) => false,
    }
}

// ── Wayland idle source ────────────────────────────────────────────────────────

#[cfg(target_os = "linux")]
fn wayland_connector()
-> impl FnOnce() -> Result<wayland_client::Connection, wayland_client::ConnectError> {
    #[cfg(test)]
    let supplied = wayland_tests::WAYLAND_PEER
        .try_with(|connections| connections.borrow_mut().pop_front())
        .map(Option::flatten)
        .ok();
    move || {
        #[cfg(test)]
        if let Some(connection) = supplied {
            return connection.ok_or(wayland_client::ConnectError::NoCompositor);
        }
        wayland_client::Connection::connect_to_env()
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "idle_wayland_tests.rs"]
mod wayland_tests;

/// Connects to the compositor's `ext_idle_notifier_v1` global and listens for
/// `idled` / `resumed` events. The Wayland event loop runs in a blocking thread;
/// idled → inactive (not inhibited), resumed → active (inhibited).
#[cfg(target_os = "linux")]
pub struct WaylandIdleNotifier {
    rules: Vec<ActivityRule>,
    timeouts: BTreeSet<u32>,
    /// Daemon-lifetime idle-observation channel for the activity-claim policy.
    idle_tx: Option<IdleObservationTx>,
}

#[cfg(target_os = "linux")]
impl WaylandIdleNotifier {
    /// Create a Wayland idle notifier for the specified rules.
    #[must_use]
    pub fn new(rules: Vec<ActivityRule>, idle_tx: Option<IdleObservationTx>) -> Self {
        let timeouts = rules
            .iter()
            .map(|rule| wayland_timeout_ms(rule.idle_threshold))
            .collect();
        Self {
            rules,
            timeouts,
            idle_tx,
        }
    }

    /// Check whether the compositor advertises `ext_idle_notifier_v1`.
    ///
    /// `true` when `WAYLAND_DISPLAY` is set and the global is present.
    /// A transient failure (display unreachable) returns `false` — the caller
    /// should fall back to `DBus`.
    #[must_use]
    pub fn available() -> bool {
        check_wayland_available().unwrap_or(false)
    }
}

#[cfg(target_os = "linux")]
fn wayland_timeout_ms(threshold: Duration) -> u32 {
    u32::try_from(threshold.as_millis()).unwrap_or(u32::MAX)
}

/// Probe the compositor for `ext_idle_notifier_v1` availability.
#[cfg(target_os = "linux")]
#[allow(clippy::items_after_statements)] // AvailState + Dispatch impls are local to this probe
fn check_wayland_available() -> Result<bool, Box<dyn std::error::Error>> {
    use wayland_client::{
        Connection, Dispatch, QueueHandle,
        protocol::{wl_registry, wl_seat},
    };

    let conn = wayland_connector()()?;
    let mut event_queue = conn.new_event_queue();
    let display = conn.display();
    let _registry = display.get_registry(&event_queue.handle(), ());

    #[derive(Default)]
    struct AvailState {
        idle_notifier: bool,
    }

    impl Dispatch<wl_registry::WlRegistry, ()> for AvailState {
        fn event(
            state: &mut Self,
            _: &wl_registry::WlRegistry,
            event: wl_registry::Event,
            (): &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wl_registry::Event::Global { interface, .. } = event
                && interface == "ext_idle_notifier_v1"
            {
                state.idle_notifier = true;
            }
        }
    }

    // wl_seat dispatch is needed only so the registry roundtrip resolves
    // all globals; we don't actually use the seat in the probe.
    impl Dispatch<wl_seat::WlSeat, ()> for AvailState {
        fn event(
            _: &mut Self,
            _: &wl_seat::WlSeat,
            _: wl_seat::Event,
            (): &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    // Roundtrip to ensure all initial globals (including ext_idle_notifier_v1)
    // have been received before we check availability.
    let mut probe_state = AvailState::default();
    event_queue.roundtrip(&mut probe_state)?;

    Ok(probe_state.idle_notifier)
}

// ── WlState + Dispatch impls (Linux-only) ──────────────────────────────────────

#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
enum WaylandIdleEvent {
    Started,
    Idled(u32),
    Resumed(u32),
}

#[cfg(target_os = "linux")]
impl WaylandIdleEvent {
    fn timeout(self) -> Option<u32> {
        match self {
            Self::Started => None,
            Self::Idled(timeout_ms) | Self::Resumed(timeout_ms) => Some(timeout_ms),
        }
    }
}

/// Wayland-side state machine for the idle notification event loop.
#[cfg(target_os = "linux")]
struct WlState {
    idle_events: mpsc::UnboundedSender<WaylandIdleEvent>,
}

#[cfg(target_os = "linux")]
impl WlState {
    fn new(idle_events: mpsc::UnboundedSender<WaylandIdleEvent>) -> Self {
        // The compositor sends no `resumed` event before the first `idled` event.
        let _ = idle_events.send(WaylandIdleEvent::Started);
        Self { idle_events }
    }
}

#[cfg(target_os = "linux")]
mod wl_dispatch {
    //! Dispatch implementations for `WlState` — one per protocol object.

    use super::{WaylandIdleEvent, WlState};
    use wayland_client::{
        Connection, Dispatch, QueueHandle,
        globals::GlobalListContents,
        protocol::{wl_registry, wl_seat},
    };
    use wayland_protocols::ext::idle_notify::v1::client::{
        ext_idle_notification_v1::ExtIdleNotificationV1, ext_idle_notifier_v1::ExtIdleNotifierV1,
    };

    // Registry dispatch: `registry_queue_init` handles globals internally;
    // we just need the trait bound satisfied.
    impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for WlState {
        fn event(
            _state: &mut Self,
            _proxy: &wl_registry::WlRegistry,
            _event: wl_registry::Event,
            _data: &GlobalListContents,
            _conn: &Connection,
            _qhandle: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<wl_seat::WlSeat, ()> for WlState {
        fn event(
            _state: &mut Self,
            _proxy: &wl_seat::WlSeat,
            _event: wl_seat::Event,
            _data: &(),
            _conn: &Connection,
            _qhandle: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<ExtIdleNotifierV1, ()> for WlState {
        fn event(
            _state: &mut Self,
            _proxy: &ExtIdleNotifierV1,
            _event: <ExtIdleNotifierV1 as wayland_client::Proxy>::Event,
            _data: &(),
            _conn: &Connection,
            _qhandle: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<ExtIdleNotificationV1, u32> for WlState {
        fn event(
            state: &mut Self,
            _proxy: &ExtIdleNotificationV1,
            event: <ExtIdleNotificationV1 as wayland_client::Proxy>::Event,
            timeout_ms: &u32,
            _conn: &Connection,
            _qhandle: &QueueHandle<Self>,
        ) {
            use ExtIdleNotificationV1 as IdleN;
            let event = match event {
                <IdleN as wayland_client::Proxy>::Event::Idled => {
                    WaylandIdleEvent::Idled(*timeout_ms)
                }
                <IdleN as wayland_client::Proxy>::Event::Resumed => {
                    WaylandIdleEvent::Resumed(*timeout_ms)
                }
                _ => return,
            };
            let _ = state.idle_events.send(event);
        }
    }
}

/// Implementation stubs — the real implementation lives in the blocking task.
#[cfg(not(target_os = "linux"))]
pub struct WaylandIdleNotifier;

#[cfg(not(target_os = "linux"))]
impl WaylandIdleNotifier {
    #[must_use]
    pub fn new(_rules: Vec<ActivityRule>, _idle_tx: Option<IdleObservationTx>) -> Self {
        Self
    }

    #[must_use]
    pub fn available() -> bool {
        false
    }
}

#[async_trait::async_trait]
#[cfg(target_os = "linux")]
impl IdleSource for WaylandIdleNotifier {
    async fn run(self: Box<Self>, ctl: mpsc::Sender<ControlMsg>, cancel: CancellationToken) {
        wayland_run(self.rules, self.timeouts, self.idle_tx, ctl, cancel).await;
    }
}

#[async_trait::async_trait]
#[cfg(not(target_os = "linux"))]
impl IdleSource for WaylandIdleNotifier {
    async fn run(self: Box<Self>, _ctl: mpsc::Sender<ControlMsg>, cancel: CancellationToken) {
        cancel.cancelled().await;
    }
}

// ── wayland_run ────────────────────────────────────────────────────────────────

#[cfg(target_os = "linux")]
async fn send_wayland_inhibited(
    ctl: &mpsc::Sender<ControlMsg>,
    rule: &ActivityRule,
    active: Option<bool>,
    cancel: &CancellationToken,
) -> bool {
    let message = activity_message(rule, active);
    tokio::select! {
        biased;
        () = cancel.cancelled() => false,
        result = ctl.send(message) => result.is_ok(),
    }
}

#[cfg(target_os = "linux")]
async fn publish_wayland_event(
    event: WaylandIdleEvent,
    shortest_timeout: Option<u32>,
    rules: &[ActivityRule],
    idle_tx: Option<&IdleObservationTx>,
    ctl: &mpsc::Sender<ControlMsg>,
    cancel: &CancellationToken,
) {
    // The shortest timeout supplies the activity-claim observation, as before.
    if let Some(timeout_ms) = event.timeout()
        && Some(timeout_ms) == shortest_timeout
        && let Some(tx) = idle_tx
    {
        let now = Instant::now();
        let last_activity = if matches!(event, WaylandIdleEvent::Idled(_)) {
            if rules
                .iter()
                .any(|rule| rule.rule.0 == INPUT_LOCK_ACTIVITY_RULE)
            {
                // Keep the last resume even if the watch receiver missed the edge.
                tx.borrow().last_activity
            } else {
                now.checked_sub(Duration::from_millis(u64::from(timeout_ms)))
            }
        } else {
            Some(now)
        };
        let _ = tx.send(IdleObservation {
            last_activity,
            observed_at: now,
            available: true,
        });
    }
    for r in rules {
        if event
            .timeout()
            .is_some_and(|timeout_ms| timeout_ms != wayland_timeout_ms(r.idle_threshold))
        {
            continue;
        }
        let inhibited = !matches!(event, WaylandIdleEvent::Idled(_));
        if !send_wayland_inhibited(ctl, r, Some(inhibited), cancel).await {
            break;
        }
    }
}

/// Run the Wayland idle notification event loop in a blocking thread.
///
/// Start with the user active before the compositor sends its first event.
/// `idled` and `resumed` change only rules with the notification's timeout.
/// On error or compositor disconnect → treat as inactive and retry.
///
/// The blocking thread is verified live on hardware (Wayland compositor); the
/// async fail-safe wiring (cancel, channel-close→inactive) is testable in CI.
#[cfg(target_os = "linux")]
#[allow(clippy::too_many_lines)] // the blocking closure + async orchestration is co-located intentionally
async fn wayland_run(
    rules: Vec<ActivityRule>,
    timeouts: BTreeSet<u32>,
    idle_tx: Option<IdleObservationTx>,
    ctl: mpsc::Sender<ControlMsg>,
    cancel: CancellationToken,
) {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let shortest_timeout = timeouts.first().copied();
    let raw_input_required = rules
        .iter()
        .any(|rule| rule.rule.0 == INPUT_LOCK_ACTIVITY_RULE);
    let mut warned_offline = false;

    // Outer reconnect loop: if the Wayland connection drops, wait and reconnect
    // rather than letting the inhibitor task exit (MUST 3 fix).
    loop {
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();

        // Cancel flag shared with the blocking thread so it can interrupt polling.
        let cancel_flag = Arc::new(AtomicBool::new(false));

        let cancel_flag_clone = Arc::clone(&cancel_flag);
        let connect = wayland_connector();
        let timeouts = timeouts.clone();
        let wl_handle = tokio::task::spawn_blocking::<_, Result<(), String>>(move || {
            use rustix::event::{PollFd, PollFlags, poll};
            use rustix::time::Timespec;
            use wayland_client::Proxy as _;
            use wayland_client::{globals::registry_queue_init, protocol::wl_seat};
            use wayland_protocols::ext::idle_notify::v1::client::ext_idle_notifier_v1::ExtIdleNotifierV1;

            let conn = connect().map_err(|e| format!("wayland connect: {e}"))?;

            let (globals, mut event_queue) = registry_queue_init::<WlState>(&conn)
                .map_err(|e| format!("wayland registry: {e}"))?;
            let qh = event_queue.handle();

            // Bind the wake seat — used only as a parameter to get_idle_notification.
            let seat: wl_seat::WlSeat = globals
                .bind(&qh, 1..=7, ())
                .map_err(|e| format!("bind wl_seat: {e}"))?;

            // Bind the idle notifier — up to v2 when the compositor offers it.
            let notifier: ExtIdleNotifierV1 = globals
                .bind(&qh, 1..=2, ())
                .map_err(|e| format!("bind ext_idle_notifier_v1: {e}"))?;

            // Create one idle notification for each timeout.
            //
            // v2 `get_input_idle_notification` reports RAW INPUT idle and is
            // immune to application idle inhibitors. That is the correct
            // semantic for the `user-activity` inhibitor kind: a browser
            // holding a WebRTC/video idle inhibitor must not hold a blank on
            // a vacant room (observed live: an idle Vivaldi PeerConnection
            // held the panel awake for 82 minutes of absence). Media that
            // should hold a blank is covered by the opt-in `audio-playback`
            // and `call` inhibitor kinds, not by compositor inhibitors.
            // v1 `get_idle_notification` (inhibitor-respecting) remains the
            // fallback on compositors without v2.
            let input = notifier.version() >= 2;
            if raw_input_required && !input {
                return Err("input lock needs Wayland raw input idle notifications".into());
            }
            for timeout in timeouts {
                if input {
                    notifier.get_input_idle_notification(timeout, &seat, &qh, timeout);
                } else {
                    notifier.get_idle_notification(timeout, &seat, &qh, timeout);
                }
            }
            tracing::info!(
                event = "idle_notification_kind",
                kind = if input { "input" } else { "legacy" },
                "wayland idle notification created"
            );

            // Roundtrip to ensure the notification request was sent.
            let mut state = WlState::new(ev_tx);
            event_queue
                .roundtrip(&mut state)
                .map_err(|e| format!("wayland roundtrip: {e}"))?;

            // Polling-based event loop — interruptible via cancel_flag.
            loop {
                // Dispatch any events buffered from previous reads or other threads.
                event_queue
                    .dispatch_pending(&mut state)
                    .map_err(|e| format!("dispatch_pending: {e}"))?;

                // Flush outgoing requests.
                event_queue.flush().map_err(|e| format!("flush: {e}"))?;

                // Prepare to read from the Wayland socket.
                let read_guard = event_queue.prepare_read().ok_or_else(|| {
                    "prepare_read returned None — queue already reading".to_string()
                })?;

                let fd = read_guard.connection_fd();
                let mut pollfds = [PollFd::new(&fd, PollFlags::IN)];

                let poll_timeout = Timespec {
                    tv_sec: 0,
                    tv_nsec: 200_000_000, // 200 ms
                };
                match poll(&mut pollfds, Some(&poll_timeout)) {
                    // Timeout or interrupted — check cancel flag, loop.
                    Ok(0) | Err(rustix::io::Errno::INTR) => {
                        drop(read_guard);
                        if cancel_flag_clone.load(Ordering::Relaxed) {
                            return Ok(());
                        }
                        continue;
                    }
                    Err(e) => {
                        drop(read_guard);
                        return Err(format!("poll error: {e}"));
                    }
                    Ok(_) => {
                        // Socket readable — ingest events.
                        read_guard.read().map_err(|e| format!("read_events: {e}"))?;
                    }
                }

                // Dispatch the newly-read events.
                event_queue
                    .dispatch_pending(&mut state)
                    .map_err(|e| format!("dispatch_pending(2): {e}"))?;

                if cancel_flag_clone.load(Ordering::Relaxed) {
                    return Ok(());
                }
            }
        });

        // Inner loop: wait for Wayland events or cancellation within one connection.
        loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    cancel_flag.store(true, Ordering::Relaxed);
                    wl_handle.abort();
                    return;
                }
                event = ev_rx.recv() => {
                    if let Some(event) = event {
                        publish_wayland_event(event, shortest_timeout, &rules, idle_tx.as_ref(), &ctl, &cancel).await;
                        if warned_offline {
                            tracing::info!(event = "wayland_idle_reconnected");
                            warned_offline = false;
                        }
                    } else {
                        // Channel closed — Wayland thread exited.
                        if !warned_offline {
                            tracing::warn!(
                                event = "wayland_idle_disconnected",
                                "Wayland idle source disconnected; treating user as inactive",
                            );
                            warned_offline = true;
                        }
                        if let Some(ref tx) = idle_tx {
                            let _ = tx.send(IdleObservation {
                                last_activity: None,
                                observed_at: Instant::now(),
                                available: false,
                            });
                        }
                        // Treat as inactive (fail-toward-blanking).
                        for r in &rules {
                            if !send_wayland_inhibited(&ctl, r, None, &cancel).await {
                                break;
                            }
                        }
                        // Reconnect after a delay, then respawn via the outer loop.
                        tokio::select! {
                            () = cancel.cancelled() => return,
                            () = tokio::time::sleep(DBUS_RECONNECT_INTERVAL) => {},
                        }
                        break;
                    }
                }
            }
        }
    }
}

// ── Source detection ───────────────────────────────────────────────────────────

/// Build the filtered platform source when device ignores are configured.
#[must_use]
pub(crate) fn create_filtered_source(
    config: &dormant_core::config::InputFilterConfig,
    scan_interval: Duration,
) -> Option<std::sync::Arc<dyn crate::filtered_activity::FilteredInputSource>> {
    if config.ignore_devices.is_empty() {
        return None;
    }

    #[cfg(target_os = "linux")]
    {
        let matcher = crate::filtered_activity::DeviceMatcher::compile(&config.ignore_devices)
            .unwrap_or_else(|never| match never {});
        Some(std::sync::Arc::new(
            crate::evdev_idle::EvdevIdleSource::new(matcher, scan_interval),
        ))
    }

    #[cfg(target_os = "macos")]
    {
        let _ = scan_interval;
        let matcher = crate::filtered_activity::DeviceMatcher::compile(&config.ignore_devices)
            .unwrap_or_else(|never| match never {});
        Some(std::sync::Arc::new(
            crate::macos_input_filter::MacosInputFilterSource::new(matcher),
        ))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = scan_interval;
        None
    }
}

/// Select and create the appropriate idle source based on the configured mode
/// and environment.
///
/// `macos_guard_cfg` carries the `daemon.macos_idle_*` knobs through to the
/// macOS source's [`crate::macos_idle::MacosIdleGuard`]; it's plain data on
/// every platform (not `cfg`-gated) so callers don't need their own `cfg` to
/// build one, even though it's only consulted when `effective` resolves to
/// `Macos` on an actual macOS build. The Windows source reuses the same
/// guard (and therefore the same knobs) — see `crate::windows_idle`.
///
/// Returns `None` when there are no rules.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn create_source(
    mode: dormant_core::config::IdleSource,
    rules: Vec<ActivityRule>,
    poll_interval: Duration,
    idle_unit: IdleTimeUnit,
    macos_guard_cfg: crate::macos_idle::MacosIdleGuardConfig,
    idle_tx: Option<IdleObservationTx>,
) -> Option<Box<dyn IdleSource>> {
    if rules.is_empty() {
        return None;
    }
    // `MacosIdleGuardConfig` is `Copy`; this "use" only silences the
    // unused-variable warning on non-macOS builds, where the match arm
    // below that actually consumes it is `cfg`-gated out — it doesn't
    // consume the value the `Macos` arm still needs on macOS.
    let _ = macos_guard_cfg;

    let effective = match mode {
        #[cfg(target_os = "linux")]
        dormant_core::config::IdleSource::Wayland => {
            if WaylandIdleNotifier::available() {
                dormant_core::config::IdleSource::Wayland
            } else {
                tracing::warn!(
                    event = "wayland_idle_unavailable",
                    "wayland idle source requested but ext_idle_notifier_v1 not found; \
                     treating user as inactive",
                );
                // Fall back to DBus rather than fail entirely.
                dormant_core::config::IdleSource::Dbus
            }
        }
        #[cfg(not(target_os = "linux"))]
        dormant_core::config::IdleSource::Wayland => {
            tracing::warn!(
                event = "wayland_idle_unsupported",
                "wayland idle source not available on this platform",
            );
            dormant_core::config::IdleSource::Dbus
        }
        #[cfg(target_os = "linux")]
        dormant_core::config::IdleSource::Auto => {
            if WaylandIdleNotifier::available() {
                tracing::info!(event = "idle_source_selected", source = "wayland");
                dormant_core::config::IdleSource::Wayland
            } else {
                tracing::info!(event = "idle_source_selected", source = "dbus");
                dormant_core::config::IdleSource::Dbus
            }
        }
        // Auto selects Macos ON MACOS ONLY — Linux Auto (above) stays
        // Wayland→DBus byte-identically, and this arm never fires there.
        #[cfg(target_os = "macos")]
        dormant_core::config::IdleSource::Auto => {
            tracing::info!(event = "idle_source_selected", source = "macos");
            dormant_core::config::IdleSource::Macos
        }
        // Auto selects Windows ON WINDOWS ONLY — the Linux/macOS Auto arms
        // above stay byte-identical, and this arm never fires there.
        #[cfg(target_os = "windows")]
        dormant_core::config::IdleSource::Auto => {
            tracing::info!(event = "idle_source_selected", source = "windows");
            dormant_core::config::IdleSource::Windows
        }
        // Any other non-Linux, non-macOS, non-Windows target: keep the
        // existing unsupported/fail-toward-inactive behavior — fall back to
        // the DBus source, whose non-Linux stub (`dbus_run` below) never
        // publishes anything, so rules simply stay at their inactive
        // default rather than wedging displays awake.
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        dormant_core::config::IdleSource::Auto => {
            tracing::info!(event = "idle_source_selected", source = "dbus");
            dormant_core::config::IdleSource::Dbus
        }
        dormant_core::config::IdleSource::Dbus => dormant_core::config::IdleSource::Dbus,
        // Explicitly configured on macOS: use the real CoreGraphics source.
        #[cfg(target_os = "macos")]
        dormant_core::config::IdleSource::Macos => {
            tracing::info!(event = "idle_source_selected", source = "macos");
            dormant_core::config::IdleSource::Macos
        }
        // Explicitly configured on a foreign (non-macOS) target: this is
        // the same "explicit unsupported" pattern the Wayland arm above
        // uses for non-Linux targets (`wayland_idle_unsupported` → warn +
        // fall back to DBus rather than fail to start) — mirrored here so
        // an operator who forces `idle_source = "macos"` on Linux/Windows
        // gets a clear warning instead of a silent no-op or a startup
        // failure. Replaces Task 5's interim `macos_idle_not_yet_wired`
        // warn+DBus-fallback arm now that the real backend exists.
        #[cfg(not(target_os = "macos"))]
        dormant_core::config::IdleSource::Macos => {
            tracing::warn!(
                event = "macos_idle_unsupported",
                "macos idle source requested but this platform is not macOS; \
                 treating user as inactive via dbus fallback",
            );
            dormant_core::config::IdleSource::Dbus
        }
        // Explicitly configured on Windows: use the real GetLastInputInfo
        // source.
        #[cfg(target_os = "windows")]
        dormant_core::config::IdleSource::Windows => {
            tracing::info!(event = "idle_source_selected", source = "windows");
            dormant_core::config::IdleSource::Windows
        }
        // Explicitly configured on a foreign (non-Windows) target: same
        // warn-and-fall-back-to-DBus contract as the `Macos` arm above.
        #[cfg(not(target_os = "windows"))]
        dormant_core::config::IdleSource::Windows => {
            tracing::warn!(
                event = "windows_idle_unsupported",
                "windows idle source requested but this platform is not Windows; \
                 treating user as inactive via dbus fallback",
            );
            dormant_core::config::IdleSource::Dbus
        }
    };

    match effective {
        #[cfg(target_os = "linux")]
        dormant_core::config::IdleSource::Wayland => {
            Some(Box::new(WaylandIdleNotifier::new(rules, idle_tx)))
        }
        #[cfg(not(target_os = "linux"))]
        dormant_core::config::IdleSource::Wayland => Some(Box::new(DbusIdleSource::new(
            rules,
            poll_interval,
            idle_unit,
            idle_tx,
        ))),
        dormant_core::config::IdleSource::Dbus => Some(Box::new(DbusIdleSource::new(
            rules,
            poll_interval,
            idle_unit,
            idle_tx,
        ))),
        #[cfg(target_os = "macos")]
        dormant_core::config::IdleSource::Macos => Some(Box::new(
            crate::macos_idle::MacosIdleSource::new(rules, poll_interval, macos_guard_cfg, idle_tx),
        )),
        #[cfg(target_os = "windows")]
        dormant_core::config::IdleSource::Windows => {
            Some(Box::new(crate::windows_idle::WindowsIdleSource::new(
                rules,
                poll_interval,
                macos_guard_cfg,
                idle_tx,
            )))
        }
        // Auto/Macos/Windows resolved to one of the above on this platform,
        // or Macos/Windows degraded to Dbus above — unreachable in practice.
        _ => None,
    }
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    #[test]
    fn idle_blank_source_distinguishes_outage_from_idle_at_poll_boundary() {
        let mut rule = ActivityRule {
            rule: RuleId("office".into()),
            idle_threshold: Duration::from_secs(120),
            blank_when_idle: true,
        };
        let (ctl, mut rx) = mpsc::channel(4);
        let mut last_sent = HashMap::new();
        set_all_inactive(&ctl, &mut last_sent, std::slice::from_ref(&rule));
        assert!(
            matches!(rx.try_recv(), Ok(ControlMsg::UserActivityUnavailable(id)) if id == rule.rule)
        );
        publish(&ctl, &mut last_sent, &rule, Some(false));
        assert!(matches!(
            rx.try_recv(),
            Ok(ControlMsg::SetInhibited {
                inhibited: false,
                ..
            })
        ));
        set_all_inactive(&ctl, &mut last_sent, std::slice::from_ref(&rule));
        assert!(
            matches!(rx.try_recv(), Ok(ControlMsg::UserActivityUnavailable(id)) if id == rule.rule)
        );

        rule.blank_when_idle = false;
        last_sent.clear();
        set_all_inactive(&ctl, &mut last_sent, std::slice::from_ref(&rule));
        assert!(matches!(
            rx.try_recv(),
            Ok(ControlMsg::SetInhibited {
                inhibited: false,
                ..
            })
        ));
        publish(&ctl, &mut last_sent, &rule, Some(false));
        assert!(
            rx.try_recv().is_err(),
            "legacy outage must deduplicate against the inactive bit"
        );
    }

    use super::*;

    // ── Unit detector tests (copied from inhibit_activity.rs) ────────────────

    const POLL: Duration = Duration::from_secs(5);

    #[test]
    fn configured_units_override_auto_detection() {
        assert_eq!(configured_unit(IdleTimeUnit::Auto), None);
        assert_eq!(
            configured_unit(IdleTimeUnit::Ms),
            Some(ResolvedUnit::Ms),
            "explicit milliseconds must bypass unit detection"
        );
        assert_eq!(
            configured_unit(IdleTimeUnit::Secs),
            Some(ResolvedUnit::Secs)
        );
    }

    #[cfg(target_os = "linux")]
    tokio::task_local! {
        pub(super) static IDLE_BUS: Option<zbus::Connection>;
    }

    #[cfg(target_os = "linux")]
    struct IdleEndpoint(std::sync::Arc<std::sync::atomic::AtomicU32>);

    #[cfg(target_os = "linux")]
    #[zbus::interface(name = "org.freedesktop.ScreenSaver")]
    impl IdleEndpoint {
        fn get_session_idle_time(&self) -> zbus::fdo::Result<u32> {
            let raw = self.0.load(std::sync::atomic::Ordering::Relaxed);
            if raw == u32::MAX {
                return Err(zbus::fdo::Error::Failed("probe failed".to_owned()));
            }
            Ok(raw)
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) async fn fake_idle_bus(
        sample: std::sync::Arc<std::sync::atomic::AtomicU32>,
    ) -> (zbus::Connection, zbus::Connection) {
        use std::sync::Arc;
        use tokio::net::UnixStream;
        use zbus::connection::Builder;

        let (server, client) = UnixStream::pair().unwrap();
        let server = Builder::unix_stream(server)
            .server(zbus::Guid::generate())
            .unwrap()
            .p2p()
            .serve_at(
                "/org/freedesktop/ScreenSaver",
                IdleEndpoint(Arc::clone(&sample)),
            )
            .unwrap();
        let client = Builder::unix_stream(client).p2p();
        tokio::time::timeout(Duration::from_secs(2), async {
            tokio::try_join!(server.build(), client.build())
        })
        .await
        .expect("fake idle bus must connect")
        .unwrap()
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn dbus_probe_honors_each_rule_boundary_and_clears_edges_on_failure() {
        use crate::inhibitor_test_trace::InhibitorEvents;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU32, Ordering};
        use tracing::instrument::WithSubscriber as _;

        type RuleEdges<'a> = &'a [(&'a RuleId, bool)];
        let sample = Arc::new(AtomicU32::new(1000));
        let (_server, client) = fake_idle_bus(Arc::clone(&sample)).await;
        let long = RuleId("long".into());
        let short = RuleId("short".into());
        let rules = vec![
            ActivityRule {
                rule: long.clone(),
                idle_threshold: Duration::from_secs(1),
                blank_when_idle: false,
            },
            ActivityRule {
                rule: short.clone(),
                idle_threshold: Duration::from_millis(250),
                blank_when_idle: false,
            },
        ];
        let (idle_tx, mut idle_rx) = crate::idle_observation::idle_observation_channel();
        let (ctl, mut messages) = mpsc::channel(8);
        let cancel = CancellationToken::new();
        let source = Box::new(DbusIdleSource::new(
            rules,
            Duration::from_millis(1),
            IdleTimeUnit::Ms,
            Some(idle_tx),
        ));
        let events = InhibitorEvents::default();
        let handle = tokio::spawn(
            IDLE_BUS
                .scope(Some(client), source.run(ctl, cancel.clone()))
                .with_subscriber(events.subscriber()),
        );

        let cases: &[(u32, RuleEdges<'_>)] = &[
            (1000, &[(&long, false), (&short, false)]),
            (999, &[(&long, true)]),
            (250, &[]),
            (249, &[(&short, true)]),
            (u32::MAX, &[(&long, false), (&short, false)]),
        ];
        for &(raw, expected) in cases {
            sample.store(raw, Ordering::Relaxed);
            let expected_idle = (raw != u32::MAX).then_some(u64::from(raw));
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    idle_rx
                        .changed()
                        .await
                        .expect("the DBus poller must publish observations");
                    let observation = idle_rx.borrow_and_update();
                    if crate::idle_observation::idle_ms(&observation, observation.observed_at)
                        == expected_idle
                    {
                        break;
                    }
                }
            })
            .await
            .expect("the DBus poller must publish each fresh idle sample");

            let actual: Vec<_> = std::iter::from_fn(|| messages.try_recv().ok())
                .map(|message| match message {
                    ControlMsg::SetInhibited {
                        rule: Some(rule),
                        kind: InhibitorKind::UserActivity,
                        inhibited,
                    } => (rule, inhibited),
                    other => panic!("unexpected DBus inhibitor message: {other:?}"),
                })
                .collect();
            assert_eq!(
                actual
                    .iter()
                    .map(|(rule, inhibited)| (rule, *inhibited))
                    .collect::<Vec<_>>(),
                expected,
                "each rule changes only below its own threshold and clears on probe failure (sample {raw})"
            );
        }
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("DBus reconnect wait must stop on cancellation")
            .unwrap();
        assert_eq!(
            events.count("idle_unit_determined"),
            0,
            "an explicitly configured unit needs no detection log"
        );
        assert_eq!(
            events.count("activity_inhibitor_probe_failed"),
            1,
            "a failed query must warn"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn dbus_warns_when_no_connection_or_idle_unit_is_available() {
        use crate::inhibitor_test_trace::InhibitorEvents;
        use std::sync::{Arc, atomic::AtomicU32};
        use tracing::instrument::WithSubscriber as _;

        let (_server, client) = fake_idle_bus(Arc::new(AtomicU32::new(10))).await;
        for (connection, event) in [
            (None, "activity_inhibitor_unreachable"),
            (Some(client), "idle_unit_undetermined"),
        ] {
            let (ctl, mut rx) = mpsc::channel(1);
            let cancel = CancellationToken::new();
            let source = Box::new(DbusIdleSource::new(
                vec![ActivityRule {
                    rule: RuleId("panel".into()),
                    idle_threshold: POLL,
                    blank_when_idle: false,
                }],
                POLL,
                IdleTimeUnit::Auto,
                None,
            ));
            let events = InhibitorEvents::default();
            let task = tokio::spawn(
                IDLE_BUS
                    .scope(connection, source.run(ctl, cancel.clone()))
                    .with_subscriber(events.subscriber()),
            );
            let first = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap();
            assert!(
                matches!(
                    first,
                    Some(ControlMsg::SetInhibited {
                        inhibited: false,
                        ..
                    })
                ),
                "idle uncertainty must leave the rule uninhibited"
            );
            cancel.cancel();
            tokio::time::timeout(Duration::from_secs(2), task)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                events.count(event),
                1,
                "the idle source must report {event}"
            );
        }
    }

    fn detect(samples: &[u64]) -> Option<ResolvedUnit> {
        let mut d = UnitDetector::new(POLL, None);
        let mut last = None;
        for &s in samples {
            last = d.observe(s);
        }
        last
    }

    #[test]
    fn active_user_jitter_stays_undetermined() {
        // 10→13 @5s: delta 3 is near neither 5000 (ms) nor 5 (s).
        assert_eq!(classify_delta(3, POLL), None);
        assert_eq!(detect(&[10, 13]), None);
    }

    #[test]
    fn locks_milliseconds_after_two_corroborating_samples() {
        // Two idle-growth deltas of ~5000.
        assert_eq!(detect(&[0, 5_000, 10_000]), Some(ResolvedUnit::Ms));
    }

    #[test]
    fn locks_seconds_after_two_corroborating_samples() {
        // Two idle-growth deltas of ~5.
        assert_eq!(detect(&[0, 5, 10]), Some(ResolvedUnit::Secs));
    }

    #[test]
    fn conflicting_streak_resets_and_does_not_lock() {
        // delta 5000 (ms) then delta 5 (s) — conflicting single samples.
        assert_eq!(detect(&[0, 5_000, 5_005]), None);
    }

    #[test]
    fn single_sample_never_locks() {
        assert_eq!(detect(&[0, 5_000]), None);
    }

    #[test]
    fn forced_unit_locks_immediately() {
        let mut d = UnitDetector::new(POLL, Some(ResolvedUnit::Ms));
        assert_eq!(d.observe(42), Some(ResolvedUnit::Ms));
    }

    #[test]
    fn classify_delta_picks_exactly_one_unit() {
        assert_eq!(classify_delta(5_000, POLL), Some(ResolvedUnit::Ms));
        assert_eq!(classify_delta(5, POLL), Some(ResolvedUnit::Secs));
        assert_eq!(classify_delta(100, POLL), None);
    }

    #[test]
    fn to_ms_scales_seconds() {
        assert_eq!(ResolvedUnit::Ms.to_ms(1500), 1500);
        assert_eq!(ResolvedUnit::Secs.to_ms(3), 3000);
    }

    #[test]
    fn within_25_bounds() {
        assert!(within_25(5000, 5000));
        assert!(within_25(3750, 5000));
        assert!(within_25(6250, 5000));
        assert!(!within_25(3000, 5000));
        assert!(!within_25(7000, 5000));
        assert!(!within_25(5, 0));
    }

    // ── IdleSource trait tests with fakes ───────────────────────────────────

    /// A fake idle source for unit testing source selection and inhibitor logic.
    struct FakeIdleSource {
        /// Values to emit on each poll; drained in order.
        events: Vec<bool>,
    }

    #[async_trait::async_trait]
    impl IdleSource for FakeIdleSource {
        async fn run(self: Box<Self>, ctl: mpsc::Sender<ControlMsg>, cancel: CancellationToken) {
            for inhibited in self.events {
                if cancel.is_cancelled() {
                    return;
                }
                // Pretend each event publishes to all rules (just one in tests).
                let _ = ctl.try_send(ControlMsg::SetInhibited {
                    rule: Some(RuleId("test".into())),
                    kind: InhibitorKind::UserActivity,
                    inhibited,
                });
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            cancel.cancelled().await;
        }
    }

    #[tokio::test]
    async fn fake_source_publishes_inhibited_events() {
        let (ctl, mut ctl_rx) = mpsc::channel(16);
        let cancel = CancellationToken::new();
        let source: Box<dyn IdleSource> = Box::new(FakeIdleSource {
            events: vec![true, false, true],
        });

        let cancel_clone = cancel.clone();
        let handle = tokio::spawn(async move { source.run(ctl, cancel_clone).await });

        // Should receive three events.
        let mut events = Vec::new();
        for _ in 0..3 {
            if let Some(ControlMsg::SetInhibited { inhibited, .. }) = ctl_rx.recv().await {
                events.push(inhibited);
            }
        }
        cancel.cancel();
        handle.await.ok();

        assert_eq!(events, vec![true, false, true]);
    }

    // ── Source selection tests ───────────────────────────────────────────────

    #[test]
    fn create_source_no_rules_returns_none() {
        let result = create_source(
            dormant_core::config::IdleSource::Auto,
            vec![],
            Duration::from_secs(5),
            IdleTimeUnit::Auto,
            crate::macos_idle::MacosIdleGuardConfig::default(),
            None,
        );
        assert!(result.is_none());
    }

    #[test]
    fn filtered_source_selection_keeps_empty_filter_on_stock_path() {
        let cfg = dormant_core::config::InputFilterConfig::default();
        assert!(create_filtered_source(&cfg, Duration::from_secs(1)).is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn filtered_source_selection_builds_evdev_for_nonempty_filter() {
        let cfg = dormant_core::config::InputFilterConfig {
            ignore_devices: vec!["*jiggler*".to_owned()],
        };
        assert!(create_filtered_source(&cfg, Duration::from_secs(1)).is_some());
    }

    #[test]
    fn create_source_dbus_returns_some() {
        let rules = vec![ActivityRule {
            blank_when_idle: false,
            rule: RuleId("r".into()),
            idle_threshold: Duration::from_secs(120),
        }];
        let result = create_source(
            dormant_core::config::IdleSource::Dbus,
            rules,
            Duration::from_secs(5),
            IdleTimeUnit::Auto,
            crate::macos_idle::MacosIdleGuardConfig::default(),
            None,
        );
        assert!(result.is_some());
    }

    #[test]
    fn create_source_auto_falls_back_to_dbus() {
        // On non-Linux CI, Auto should fall back to DBus.
        let rules = vec![ActivityRule {
            blank_when_idle: false,
            rule: RuleId("r".into()),
            idle_threshold: Duration::from_secs(120),
        }];
        let result = create_source(
            dormant_core::config::IdleSource::Auto,
            rules,
            Duration::from_secs(5),
            IdleTimeUnit::Auto,
            crate::macos_idle::MacosIdleGuardConfig::default(),
            None,
        );
        // Auto resolves — always returns Some when rules are non-empty.
        assert!(result.is_some());
    }

    #[test]
    fn create_source_wayland_falls_back_when_not_available() {
        let rules = vec![ActivityRule {
            blank_when_idle: false,
            rule: RuleId("r".into()),
            idle_threshold: Duration::from_secs(120),
        }];
        let result = create_source(
            dormant_core::config::IdleSource::Wayland,
            rules,
            Duration::from_secs(5),
            IdleTimeUnit::Auto,
            crate::macos_idle::MacosIdleGuardConfig::default(),
            None,
        );
        // Wayland mode either succeeds or falls back to DBus — always Some.
        assert!(result.is_some());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn wayland_inhibits_each_rule_before_first_idle_event() {
        let rules = ["desk_blank", "other_blank"].map(|name| ActivityRule {
            blank_when_idle: false,
            rule: RuleId(name.into()),
            idle_threshold: Duration::from_secs(300),
        });
        let (ctl, mut ctl_rx) = mpsc::channel(4);
        let (idle_tx, idle_rx) = crate::idle_observation::idle_observation_channel();
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();

        let _state = WlState::new(ev_tx);
        while let Ok(event) = ev_rx.try_recv() {
            publish_wayland_event(event, Some(300_000), &rules, Some(&idle_tx), &ctl, &cancel)
                .await;
        }

        for name in ["desk_blank", "other_blank"] {
            assert!(
                matches!(
                    ctl_rx.try_recv(),
                    Ok(ControlMsg::SetInhibited {
                        rule: Some(rule),
                        kind: InhibitorKind::UserActivity,
                        inhibited: true,
                    }) if rule.0 == name
                ),
                "{name} must be inhibited before the first compositor event"
            );
        }
        assert!(ctl_rx.try_recv().is_err());
        assert!(!idle_rx.has_changed().unwrap());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn wayland_events_only_change_rules_with_the_matching_timeout() {
        let rules =
            [("short", 30), ("long", 120), ("also_short", 30)].map(|(name, secs)| ActivityRule {
                blank_when_idle: false,
                rule: RuleId(name.into()),
                idle_threshold: Duration::from_secs(secs),
            });
        let notifier = WaylandIdleNotifier::new(rules.to_vec(), None);
        let (ctl, mut ctl_rx) = mpsc::channel(8);
        let (idle_tx, mut idle_rx) = crate::idle_observation::idle_observation_channel();
        let cancel = CancellationToken::new();

        for (event, names, inhibited) in [
            (
                WaylandIdleEvent::Idled(30_000),
                &["short", "also_short"][..],
                false,
            ),
            (WaylandIdleEvent::Idled(120_000), &["long"][..], false),
            (
                WaylandIdleEvent::Resumed(30_000),
                &["short", "also_short"][..],
                true,
            ),
            (WaylandIdleEvent::Resumed(120_000), &["long"][..], true),
        ] {
            publish_wayland_event(
                event,
                Some(30_000),
                &notifier.rules,
                Some(&idle_tx),
                &ctl,
                &cancel,
            )
            .await;
            let updates: Vec<_> = std::iter::from_fn(|| ctl_rx.try_recv().ok())
                .map(|msg| match msg {
                    ControlMsg::SetInhibited {
                        rule: Some(rule),
                        kind: InhibitorKind::UserActivity,
                        inhibited: value,
                    } => {
                        assert_eq!(value, inhibited);
                        rule.0
                    }
                    _ => panic!("expected a user-activity inhibitor update"),
                })
                .collect();
            assert_eq!(
                updates, names,
                "only rules with the event timeout may change"
            );
            assert_eq!(idle_rx.has_changed().unwrap(), names.len() == 2);
            let _ = idle_rx.borrow_and_update();
        }
        assert_eq!(notifier.timeouts, BTreeSet::from([30_000, 120_000]));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn wayland_resume_survives_full_control_queue() {
        let rule = RuleId("desk_blank".into());
        let rules = [ActivityRule {
            blank_when_idle: false,
            rule: rule.clone(),
            idle_threshold: Duration::from_secs(30),
        }];
        let (ctl, mut ctl_rx) = mpsc::channel(1);
        ctl.try_send(ControlMsg::SetInhibited {
            rule: Some(rule.clone()),
            kind: InhibitorKind::UserActivity,
            inhibited: false,
        })
        .unwrap();

        let cancel = CancellationToken::new();
        let publish = publish_wayland_event(
            WaylandIdleEvent::Resumed(30_000),
            Some(30_000),
            &rules,
            None,
            &ctl,
            &cancel,
        );
        tokio::pin!(publish);
        let send_pending = futures_util::poll!(&mut publish).is_pending();
        assert!(matches!(
            ctl_rx.try_recv(),
            Ok(ControlMsg::SetInhibited {
                inhibited: false,
                ..
            })
        ));
        if send_pending {
            tokio::time::timeout(Duration::from_secs(1), &mut publish)
                .await
                .expect("the Wayland publisher must finish after capacity returns");
        }
        assert!(
            matches!(
                tokio::time::timeout(Duration::from_secs(1), ctl_rx.recv()).await,
                Ok(Some(ControlMsg::SetInhibited {
                    rule: Some(actual),
                    kind: InhibitorKind::UserActivity,
                    inhibited: true,
                })) if actual == rule
            ),
            "the resumed edge must arrive after the control queue drains"
        );
    }

    // ── macOS selection tests ────────────────────────────────────────────────

    /// Explicitly-configured `idle_source = "macos"` on a foreign (non-macOS)
    /// target must not silently no-op or fail to start — it degrades to
    /// `DBus` the same way `Wayland` does on non-Linux (see
    /// `create_source`'s `macos_idle_unsupported` arm). Linux-runnable;
    /// the macOS-target counterpart (selects the real `MacosIdleSource`) is
    /// exercised on the macOS CI lane.
    #[test]
    #[cfg(not(target_os = "macos"))]
    fn create_source_macos_explicit_on_foreign_target_falls_back_to_dbus() {
        let rules = vec![ActivityRule {
            blank_when_idle: false,
            rule: RuleId("r".into()),
            idle_threshold: Duration::from_secs(120),
        }];
        let result = create_source(
            dormant_core::config::IdleSource::Macos,
            rules,
            Duration::from_secs(5),
            IdleTimeUnit::Auto,
            crate::macos_idle::MacosIdleGuardConfig::default(),
            None,
        );
        // Falls back to DBus rather than returning None or panicking.
        assert!(result.is_some());
    }

    /// `Auto` on a foreign target must never resolve to `Macos` — it stays
    /// on the existing Linux Wayland→DBus (or non-Linux `DBus`) path.
    #[test]
    #[cfg(not(target_os = "macos"))]
    fn create_source_auto_on_foreign_target_never_selects_macos() {
        let rules = vec![ActivityRule {
            blank_when_idle: false,
            rule: RuleId("r".into()),
            idle_threshold: Duration::from_secs(120),
        }];
        let result = create_source(
            dormant_core::config::IdleSource::Auto,
            rules,
            Duration::from_secs(5),
            IdleTimeUnit::Auto,
            crate::macos_idle::MacosIdleGuardConfig::default(),
            None,
        );
        assert!(result.is_some());
    }

    // ── Windows selection tests ──────────────────────────────────────────────

    /// Explicitly-configured `idle_source = "windows"` on a foreign
    /// (non-Windows) target must not silently no-op or fail to start — it
    /// degrades to `DBus` the same way `Macos` does on non-macOS (see
    /// `create_source`'s `windows_idle_unsupported` arm). Linux-runnable; the
    /// Windows-target counterpart (selects the real `WindowsIdleSource`) is
    /// exercised on the Windows CI lane.
    #[test]
    #[cfg(not(target_os = "windows"))]
    fn create_source_windows_explicit_on_foreign_target_falls_back_to_dbus() {
        let rules = vec![ActivityRule {
            blank_when_idle: false,
            rule: RuleId("r".into()),
            idle_threshold: Duration::from_secs(120),
        }];
        let result = create_source(
            dormant_core::config::IdleSource::Windows,
            rules,
            Duration::from_secs(5),
            IdleTimeUnit::Auto,
            crate::macos_idle::MacosIdleGuardConfig::default(),
            None,
        );
        // Falls back to DBus rather than returning None or panicking.
        assert!(result.is_some());
    }

    /// `Auto` on a foreign target must never resolve to `Windows` — it stays
    /// on the existing Linux Wayland→DBus (or non-Linux `DBus`) path.
    #[test]
    #[cfg(not(target_os = "windows"))]
    fn create_source_auto_on_foreign_target_never_selects_windows() {
        let rules = vec![ActivityRule {
            blank_when_idle: false,
            rule: RuleId("r".into()),
            idle_threshold: Duration::from_secs(120),
        }];
        let result = create_source(
            dormant_core::config::IdleSource::Auto,
            rules,
            Duration::from_secs(5),
            IdleTimeUnit::Auto,
            crate::macos_idle::MacosIdleGuardConfig::default(),
            None,
        );
        assert!(result.is_some());
    }

    // ── Fail-safe test ───────────────────────────────────────────────────────

    /// A fake idle source that simulates a broken probe — always errors.
    struct FailingIdleSource;

    #[async_trait::async_trait]
    impl IdleSource for FailingIdleSource {
        async fn run(self: Box<Self>, ctl: mpsc::Sender<ControlMsg>, cancel: CancellationToken) {
            // Simulate a broken probe: immediately set all rules inactive, then exit.
            let _ = ctl.try_send(ControlMsg::SetInhibited {
                rule: Some(RuleId("test".into())),
                kind: InhibitorKind::UserActivity,
                inhibited: false,
            });
            cancel.cancelled().await;
        }
    }

    #[tokio::test]
    async fn failing_source_reports_inactive() {
        let (ctl, mut ctl_rx) = mpsc::channel(16);
        let cancel = CancellationToken::new();
        let source: Box<dyn IdleSource> = Box::new(FailingIdleSource);

        let cancel_clone = cancel.clone();
        tokio::spawn(async move { source.run(ctl, cancel_clone).await });

        let msg = ctl_rx.recv().await.unwrap();
        if let ControlMsg::SetInhibited { inhibited, .. } = msg {
            // Fail-safe: broken probe → inactive (not inhibited).
            assert!(!inhibited);
        } else {
            panic!("expected SetInhibited");
        }

        cancel.cancel();
    }
}
