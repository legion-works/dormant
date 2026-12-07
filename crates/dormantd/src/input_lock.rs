//! Persistent shared-display input locks and local input policy.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use dormant_core::config::defaults::INPUT_LOCK_ACTIVITY_POLL_INTERVAL;
use dormant_core::config::{Config, DisplayScope};
use dormant_core::types::DisplayId;
use tokio::sync::{Notify, mpsc};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::idle_observation::IdleObservationRx;

#[path = "input_lock_mqtt.rs"]
mod input_lock_mqtt;

/// MQTT worker entry point for the daemon.
pub(crate) use input_lock_mqtt::sync_mqtt;

#[cfg(test)]
#[path = "input_lock_mqtt/mqtt_integration.rs"]
mod mqtt_integration;

const FILE: &str = "input-locks.json";
type Overrides = BTreeMap<String, Option<u8>>;

/// Start an idle source for the input lock without sending rule updates.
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
            idle_threshold: INPUT_LOCK_ACTIVITY_POLL_INTERVAL,
            blank_when_idle: false,
        }],
        INPUT_LOCK_ACTIVITY_POLL_INTERVAL,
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

/// Store lock values and local observations for shared displays.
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

/// An operator request to set or remove a display input lock.
#[derive(Clone, Copy)]
pub(crate) enum LockRequest {
    /// Use the specified code or the configured default.
    Lock(Option<u8>),
    /// Remove the lock and ignore the configured lock code.
    Unlock,
}

/// Stop lock checks for this operator pull until the guard drops.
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
    /// Load saved overrides. Use configuration defaults if none can be read.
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

    /// Use an applicable saved override before the configured lock code.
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

    /// Stop lock checks while the guard is active.
    pub(crate) fn begin_operator_pull(&self, display: &DisplayId) -> OperatorPull<'_> {
        *self.pulls().entry(display.clone()).or_default() += 1;
        OperatorPull {
            locks: self,
            display: display.clone(),
        }
    }

    /// Check if an operator pull is active.
    pub(crate) fn operator_pull_active(&self, display: &DisplayId) -> bool {
        self.pulls().contains_key(display)
    }

    /// Record input from the render surface for the next reclaim check.
    #[cfg(feature = "render")]
    pub(crate) fn record_input_wake(&self, display: &DisplayId) {
        self.wakes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(display.clone(), Instant::now());
    }

    /// Get the last input wake from this display's render surface.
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

    /// Clear the loss check. Do not use the same input again.
    pub(crate) fn clear_loss(&self, display: &DisplayId) {
        if let Some(entry) = self.observations().get_mut(display) {
            entry.off_code = None;
            entry.off_count = 0;
            entry.confirmed = None;
            entry.logged_no_source = false;
        }
    }

    /// Cancel the wait for input after a refusal.
    pub(crate) fn clear_refusal(&self, display: &DisplayId) {
        if let Some(entry) = self.observations().get_mut(display) {
            entry.refused = None;
        }
    }

    /// Start the wait for new input before a refused arrival can wake.
    pub(crate) fn refuse_arrival(&self, display: &DisplayId, now: Instant) {
        self.observations()
            .entry(display.clone())
            .or_default()
            .refused = Some(now);
    }

    /// Request one wake if local input occurred after the refusal.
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

    /// Let this host reclaim the display after loss and new input. Use that input one time.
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

    /// Get the lock codes in use. Do not include unlocked displays.
    pub(crate) fn snapshot(&self, cfg: &Config) -> BTreeMap<DisplayId, u8> {
        cfg.displays
            .keys()
            .filter_map(|name| {
                let display = DisplayId(name.clone());
                self.code(cfg, &display).map(|code| (display, code))
            })
            .collect()
    }

    /// Get the codes an operator can lock to without specifying a code.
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

    /// Replace the source for local idle observations.
    pub(crate) fn set_activity_source(&self, rx: IdleObservationRx) {
        *self
            .activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(rx);
    }

    /// Get the last observation if the source channel is open.
    pub(crate) fn activity(&self) -> Option<crate::idle_observation::IdleObservation> {
        self.activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .filter(|rx| rx.has_changed().is_ok())
            .map(|rx| rx.borrow().clone())
    }

    /// Save an operator request before it changes the live or published lock.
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
}
