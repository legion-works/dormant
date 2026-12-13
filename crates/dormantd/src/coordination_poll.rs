//! Periodic shared-display ownership polling.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use dormant_core::config::{Config, DisplayScope, defaults};
use dormant_core::coordination::{
    COORD_POLL_FAILING_LOG_INTERVAL, CoordinationHandle, InputCodeAliases, InputObservation,
    InputSourceObservation, OwnershipFlapPolicy,
};
use dormant_core::rules::{ControlMsg, DaemonEvent};
use dormant_core::traits::CommandSink;
use dormant_core::types::DisplayId;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::direct_switch::{DirectSwitchHandle, SwitchReason};

/// Bounded timeout on the in-process presence-confirmed query that gates
/// `on_observed_gain`. The answer is a near-instant lookup on the rules
/// engine's zone state, so a one-second ceiling is generous — the cap
/// exists so a wedged engine (rules loop blocked on a sensor) cannot stall
/// the poller's pending-release path indefinitely.
const OBSERVED_GAIN_PRESENCE_QUERY_TIMEOUT: Duration = Duration::from_secs(1);

// Ownership commands must continue if the sysfs read does not complete.
const LOCAL_SIGNAL_LOG_TIMEOUT: Duration = Duration::from_millis(100);

/// Dependencies required by the shared-display ownership poller.
pub struct CoordinationPollDeps {
    /// Reloadable configuration, including the polling cadence and shared displays.
    pub config_rx: watch::Receiver<Arc<Config>>,
    /// Front control channel, which remains valid through generation swaps.
    pub ctl_tx: mpsc::Sender<ControlMsg>,
    /// Current generation's display executors.
    pub executors_rx: watch::Receiver<Arc<HashMap<DisplayId, Arc<dyn CommandSink>>>>,
    /// Daemon-lifetime ownership verdict cache.
    pub state: CoordinationHandle,
    /// Daemon-lifetime cancellation token.
    pub cancel: CancellationToken,
    /// Direct switch handle for firing post-hoc observed ownership hooks.
    /// `None` in tests that don't need hook firing.
    pub direct_switch: Option<Arc<DirectSwitchHandle>>,
    /// Connector identity and signal source for shared displays.
    pub panel_reader: Arc<dyn dormant_displays::connector_panel::ConnectorPanelReader>,
}

/// Spawn the shared-display ownership poller.
#[must_use]
pub fn spawn(deps: CoordinationPollDeps) -> tokio::task::JoinHandle<()> {
    tokio::spawn(run(deps))
}

struct ReprobeState {
    last_attempt: Instant,
    next_interval: Duration,
}

/// Rate-limit state for `coord_poll_unknown_code`, one entry per display.
#[derive(Default)]
struct UnknownCodeLog {
    last_logged: Option<Instant>,
    unlogged: std::collections::BTreeSet<u8>,
    unlogged_reads: u32,
}

async fn run(mut deps: CoordinationPollDeps) {
    let mut interval = new_interval(deps.config_rx.borrow().coordination.poll_interval);
    let mut last_failing_log = HashMap::new();
    let mut unknown_code_log = HashMap::new();
    let mut last_state_read: HashMap<DisplayId, Instant> = HashMap::new();
    let mut reprobe_state: HashMap<DisplayId, ReprobeState> = HashMap::new();
    let mut pending_observed_gain: HashSet<DisplayId> = HashSet::new();
    let mut panel_mismatches = HashSet::new();
    loop {
        tokio::select! {
            () = deps.cancel.cancelled() => break,
            changed = deps.config_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                interval = new_interval(deps.config_rx.borrow().coordination.poll_interval);
            }
            _ = interval.tick() => poll_once(
                &deps,
                &mut last_failing_log,
                &mut unknown_code_log,
                &mut last_state_read,
                &mut reprobe_state,
                &mut pending_observed_gain,
                &mut panel_mismatches,
            ).await,
        }
    }
}

fn new_interval(period: Duration) -> tokio::time::Interval {
    let period = period.max(Duration::from_millis(1));
    let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    interval
}

async fn maybe_reprobe(
    display_id: &DisplayId,
    executor: &dyn CommandSink,
    config: &Config,
    failures: u32,
    reprobe_state: &mut HashMap<DisplayId, ReprobeState>,
) {
    let coordination = &config.coordination;
    if failures < coordination.reprobe_failure_threshold {
        return;
    }
    let now = Instant::now();
    let floor = coordination.reprobe_interval;
    let current_interval = reprobe_state
        .get(display_id)
        .map_or(floor, |state| state.next_interval.max(floor));
    if reprobe_state
        .get(display_id)
        .is_some_and(|state| now.duration_since(state.last_attempt) < current_interval)
    {
        return;
    }

    tracing::warn!(
        event = "coord_poll_reprobe_attempt",
        display = %display_id,
        consecutive_failures = failures,
        interval = ?current_interval,
    );
    match executor.reprobe().await {
        Ok(()) => tracing::info!(
            event = "coord_poll_reprobe_ok",
            display = %display_id,
            interval = ?current_interval,
        ),
        Err(error) => tracing::warn!(
            event = "coord_poll_reprobe_failed",
            display = %display_id,
            interval = ?current_interval,
            error = %error,
        ),
    }
    let next_interval = current_interval
        .checked_mul(2)
        .unwrap_or(defaults::COORDINATION_REPROBE_MAX_INTERVAL)
        .min(defaults::COORDINATION_REPROBE_MAX_INTERVAL);
    reprobe_state.insert(
        display_id.clone(),
        ReprobeState {
            last_attempt: now,
            next_interval,
        },
    );
}

#[allow(clippy::too_many_lines)]
async fn poll_once(
    deps: &CoordinationPollDeps,
    last_failing_log: &mut HashMap<DisplayId, Instant>,
    unknown_code_log: &mut HashMap<DisplayId, UnknownCodeLog>,
    last_state_read: &mut HashMap<DisplayId, Instant>,
    reprobe_state: &mut HashMap<DisplayId, ReprobeState>,
    pending_observed_gain: &mut HashSet<DisplayId>,
    panel_mismatches: &mut HashSet<DisplayId>,
) {
    let executors = deps.executors_rx.borrow().clone();
    // Reload intentionally publishes this sentinel while an old generation tears down.
    if executors.is_empty() {
        return;
    }

    let config = deps.config_rx.borrow().clone();
    drain_pending_observed_gain(deps, &config, pending_observed_gain).await;
    let state_poll_interval = config.coordination.effective_state_poll_interval();
    let now = Instant::now();
    // Snapshot once per tick: displays not due for a state read preserve their
    // last recorded panel_state, so `record_input_observation` rewrites the
    // same value and the DisplaySnapshot field stays stable between state
    // reads.
    let prior_panel_state = deps.state.snapshot();
    for (name, display_config) in &config.displays {
        if display_config.scope != DisplayScope::Shared {
            continue;
        }
        let Some(expected) = display_config.shared_input_code else {
            continue;
        };
        let display_id = DisplayId(name.clone());
        let Some(executor) = executors.get(&display_id) else {
            continue;
        };

        let aliases = InputCodeAliases {
            local_read: expected,
            local_write: display_config.shared_input_write_code.unwrap_or(expected),
            peer_read: display_config.shared_peer_input_code,
            peer_write: display_config.shared_peer_input_write_code,
        };

        let connector = display_config
            .compositor_output
            .as_deref()
            .or(display_config.output.as_deref());
        let panel = if let Some(expected_panel) = &display_config.output_panel {
            let found = if let Some(connector) = connector {
                deps.panel_reader.identity(connector).await
            } else {
                None
            };
            let panel = dormant_core::output_panel::classify(expected_panel, found.as_deref());
            if let dormant_core::output_panel::OutputPanel::Mismatch { found } = &panel
                && panel_mismatches.insert(display_id.clone())
            {
                tracing::warn!(event = "output_panel_mismatch", display = %display_id,
                    connector = connector.unwrap_or(""), expected = %expected_panel, found = %found);
            }
            panel
        } else {
            dormant_core::output_panel::OutputPanel::Unknown
        };
        let panel_mismatch = matches!(
            panel,
            dormant_core::output_panel::OutputPanel::Mismatch { .. }
        );
        if !panel_mismatch && panel_mismatches.remove(&display_id) {
            tracing::info!(event = "output_panel_restored", display = %display_id);
        }

        // Ownership arbitration (VCP 0x60) runs every tick; panel-state cosmetics
        // (brightness/power) refresh only at the slower state_poll cadence to
        // cut per-transaction i2c traffic on cached-fd NVIDIA nodes. Hardware
        // reads may wait on controller locks; mutate the verdict cache only
        // after the input read (and, on a due tick, the state read) completes.
        // The mismatch arm carries no readback: `expected` only keeps the shared
        // dispatcher below reachable, so `observed` is a placeholder there and
        // every use of it must check `panel_mismatch` first.
        // transition dispatcher below reachable; the core receives panel evidence.
        let input = if panel_mismatch {
            Ok(Some(expected))
        } else {
            executor.read_input_source_sampled().await
        };
        let due = last_state_read
            .get(&display_id)
            .is_none_or(|last| now.duration_since(*last) >= state_poll_interval);
        let panel_state = if panel_mismatch {
            None
        } else if due {
            let panel_state = executor.read_state_sampled().await;
            if panel_state.is_some() {
                last_state_read.insert(display_id.clone(), now);
            }
            panel_state
        } else {
            prior_panel_state
                .get(&display_id)
                .and_then(|record| record.panel_state.clone())
        };
        if let Ok(Some(observed)) = input {
            // Validate against the configured code set (issue #138 part B).
            // A read that decodes to a value which is neither the local nor
            // peer input code is not a meaningful observation — concurrent
            // DDC traffic garbles the byte stream, and the resulting code
            // cannot be distinguished from the operator selecting an OSD
            // input. Treat it as a failed observation for ownership only:
            // hold the last verdict rather than feeding it through the
            // debounce, but do not re-probe a controller that did respond.
            let classification = aliases.classify(observed);
            if !panel_mismatch && matches!(classification, InputSourceObservation::Unknown(_)) {
                deps.state.record_unknown_input(&display_id);
                // A panel without a signal scans its inputs, so unknown codes
                // can alternate on every tick. Log at most once per interval
                // and name every unknown code seen since the previous line.
                let log = unknown_code_log.entry(display_id.clone()).or_default();
                log.unlogged.insert(observed);
                log.unlogged_reads = log.unlogged_reads.saturating_add(1);
                if log
                    .last_logged
                    .is_none_or(|last| now.duration_since(last) >= COORD_POLL_FAILING_LOG_INTERVAL)
                {
                    let codes = log
                        .unlogged
                        .iter()
                        .map(u8::to_string)
                        .collect::<Vec<_>>()
                        .join(",");
                    tracing::warn!(
                        event = "coord_poll_unknown_code",
                        display = %display_id,
                        observed,
                        codes = %codes,
                        unknown_reads = log.unlogged_reads,
                        local_read = aliases.local_read,
                        local_write = aliases.local_write,
                        peer_read = aliases.peer_read.map_or_else(|| "none".to_string(), |code| code.to_string()),
                        peer_write = aliases.peer_write.map_or_else(|| "none".to_string(), |code| code.to_string()),
                    );
                    log.unlogged.clear();
                    log.unlogged_reads = 0;
                    log.last_logged = Some(now);
                }
                if let Some(ds) = &deps.direct_switch {
                    ds.input_locks.clear_loss(&display_id);
                }
                continue; // `for` loop — skip the rest of this display's tick
            }

            let before = deps.state.snapshot();
            let refuse_gain = deps.direct_switch.as_ref().is_some_and(|ds| {
                ds.input_locks
                    .code(&config, &display_id)
                    .is_some_and(|code| code != expected)
                    && !ds.input_locks.operator_pull_active(&display_id)
            });
            let outcome = if panel_mismatch {
                deps.state.record_panel_mismatch_at(
                    &display_id,
                    config.coordination.loss_confirmations,
                    now.into_std(),
                )
            } else {
                deps.state.record_input_observation_at(
                    &display_id,
                    InputObservation {
                        refuse_gain,
                        observed,
                        aliases: &aliases,
                        panel_state,
                    },
                    config.coordination.loss_confirmations,
                    OwnershipFlapPolicy {
                        threshold: config.coordination.flap_threshold,
                        window: config.coordination.flap_window,
                        settle: config.coordination.flap_settle,
                    },
                    now.into_std(),
                )
            };
            let previous = before.get(&display_id);
            if !panel_mismatch
                && previous.is_some_and(|record| {
                    !record.has_successful_input_read || record.has_unusable_input_since_success()
                })
            {
                tracing::info!(event = "coord_poll_ok", display = %display_id);
            }
            last_failing_log.remove(&display_id);
            if let Some(state) = reprobe_state.get_mut(&display_id) {
                state.next_interval = config.coordination.reprobe_interval;
            }
            // Observability for the issue #134 garbled-read path: a successful
            // but inconsistent `0x60` reading (cross-machine DDC traffic) sails
            // through the existing failure-counter path without a log line, so
            // emit a literal anchor whenever consecutive successful observations
            // disagree — operators have no other signal that the bus is dirty.
            if let Some(previous_code) = outcome.disagreement_with {
                tracing::warn!(
                    event = "coord_poll_disagreement",
                    display = %display_id,
                    previous_code,
                    observed,
                );
            }
            if let Some(previous_code) = outcome.contested_readback_changed {
                tracing::debug!(
                    event = "coord_contested_readback_changed",
                    display = %display_id,
                    previous_code,
                    observed,
                    "input-source readback changed during contested hold",
                );
            }
            if outcome.entered_contested {
                tracing::warn!(
                    event = "coord_ownership_contested",
                    display = %display_id,
                    transitions = config.coordination.flap_threshold,
                    window_s = config.coordination.flap_window.as_secs(),
                );
            }
            if outcome.settled {
                tracing::info!(event = "coord_ownership_settled", display = %display_id);
            }
            // A potential ownership loss is held pending further confirmations
            // (issue #134). Surfacing the deferred count lets operators see the
            // debounce in flight rather than mistaking the silence for a stall.
            if let Some(pending_count) = outcome.deferred_loss_count {
                if panel_mismatch {
                    // `observed` holds the placeholder local code on a mismatch
                    // tick; logging it would read as a local readback.
                    tracing::info!(
                        event = "coord_ownership_loss_deferred",
                        display = %display_id,
                        pending_count,
                        cause = "output_panel_mismatch",
                    );
                } else {
                    tracing::info!(
                        event = "coord_ownership_loss_deferred",
                        display = %display_id,
                        pending_count,
                        observed,
                    );
                }
            }
            // A potential ownership gain is held pending further confirmations
            // (symmetric debounce). Surfacing the deferred count mirrors the
            // loss-deferred log so operators can see the gain in flight.
            if let Some(pending_count) = outcome.deferred_gain_count {
                tracing::info!(
                    event = "coord_ownership_gain_deferred",
                    display = %display_id,
                    pending_count,
                    observed,
                );
            }
            let owned = !panel_mismatch && matches!(classification, InputSourceObservation::Local);
            let gain = outcome.committed_prior_owned == Some(false);
            let refused = owned
                && !outcome.entered_contested
                && refuse_gain
                && (gain || outcome.observed_return);
            if refused && let Some(ds) = &deps.direct_switch {
                pending_observed_gain.remove(&display_id);
                if ds
                    .input_locks
                    .activity()
                    .is_some_and(|sample| sample.available && sample.last_activity.is_some())
                {
                    ds.input_locks.refuse_arrival(&display_id, Instant::now());
                    let _ = deps
                        .ctl_tx
                        .send(ControlMsg::InputLockRefuseArrival(display_id.clone()))
                        .await;
                    tracing::info!(event = "input_lock_refused_arrival", display = %display_id);
                } else {
                    tracing::info!(
                        event = "input_lock_refused_arrival_no_blank",
                        display = %display_id,
                        reason = "no_activity_source",
                    );
                }
            }
            let local_signal = if (outcome.committed_prior_owned.is_some()
                || outcome.observed_return)
                && let Some(connector) = connector
            {
                match tokio::time::timeout(
                    LOCAL_SIGNAL_LOG_TIMEOUT,
                    deps.panel_reader.signal_active(connector),
                )
                .await
                {
                    Ok(Some(true)) => "on",
                    Ok(Some(false)) => "off",
                    _ => "unknown",
                }
            } else {
                "unknown"
            };
            if let Some(previous_owned) = outcome.committed_prior_owned {
                tracing::info!(event = "coord_ownership_changed", display = %display_id, previous_owned, owned, local_signal);
                // Feed ownership to the rules engine first so it wakes the
                // display before consumers see the event.
                if !refused {
                    let _ = deps
                        .ctl_tx
                        .send(ControlMsg::OwnershipPoll {
                            display: display_id.clone(),
                        })
                        .await;
                }
                // Emit ownership event for debounced poll transition.
                let _ = deps
                    .ctl_tx
                    .send(ControlMsg::PublishDaemonEvent(DaemonEvent::Ownership {
                        display: display_id.clone(),
                        owned,
                        observed_input_code: (!panel_mismatch).then_some(observed),
                        written_code: None,
                        cause: "poll".to_string(),
                        verified: None,
                        degraded: false,
                    }))
                    .await;
                // Committed-transition hooks do not write the panel input or
                // retry a failed hook.
                if let Some(ref ds) = deps.direct_switch {
                    if previous_owned {
                        // Committed loss: drop any deferred hook for this
                        // display — by the time the panel is re-claimed
                        // (if ever), this transition is no longer the
                        // trigger.
                        pending_observed_gain.remove(&display_id);
                        ds.notify_observed_loss(&display_id).await;
                    } else if owned && !refused {
                        // Committed ownership gain — gate the post-hoc hook
                        // on confirmed presence when the display opts in
                        // (default true; a panel hunting inputs overnight
                        // must not light downstream consumers).
                        fire_observed_gain_with_presence_gate(
                            deps,
                            &config,
                            &display_id,
                            pending_observed_gain,
                            ds,
                        )
                        .await;
                    }
                }
            }
            if outcome.observed_return {
                tracing::info!(event = "coord_ownership_returned", display = %display_id, observed, local_signal);
                if !refused && let Some(ref ds) = deps.direct_switch {
                    fire_observed_gain_with_presence_gate(
                        deps,
                        &config,
                        &display_id,
                        pending_observed_gain,
                        ds,
                    )
                    .await;
                }
            }
            update_input_lock(
                deps,
                &config,
                &display_id,
                expected,
                (!panel_mismatch).then_some(observed),
                owned,
                outcome.committed_prior_owned == Some(true),
            )
            .await;
        } else {
            let (kind, error) = match input {
                Err(error) if error == dormant_displays::vcp_ops::INPUT_SOURCE_SKIPPED => {
                    deps.state.record_skipped_input(&display_id);
                    tracing::debug!(event = "coord_poll_skipped", display = %display_id, error = %error);
                    continue;
                }
                Err(error) => ("error", error),
                Ok(None) => ("no_readback", String::new()),
                Ok(Some(_)) => unreachable!("successful readback handled above"),
            };
            deps.state.record_failure(&display_id);
            if let Some(ds) = &deps.direct_switch {
                ds.input_locks.clear_loss(&display_id);
            }
            let failures = deps
                .state
                .snapshot()
                .get(&display_id)
                .map_or(0, |record| record.consecutive_failures);
            maybe_reprobe(
                &display_id,
                executor.as_ref(),
                &config,
                failures,
                reprobe_state,
            )
            .await;
            let now = Instant::now();
            if failures >= 2
                && last_failing_log
                    .get(&display_id)
                    .is_none_or(|last| now.duration_since(*last) >= COORD_POLL_FAILING_LOG_INTERVAL)
            {
                tracing::warn!(event = "coord_poll_failing", display = %display_id, consecutive_failures = failures, kind, error = error.as_str());
                last_failing_log.insert(display_id, now);
            }
        }
    }
    // A display whose shared scope was removed (config reload, ownership
    // dispute settled) keeps no carry-over pending gain — its hook either
    // already fired or is irrelevant now.
    pending_observed_gain.retain(|display_id| {
        config
            .displays
            .get(&display_id.0)
            .is_some_and(|dc| dc.scope == DisplayScope::Shared)
    });
}

/// Use new input to wake after a refusal or reclaim the locked input.
async fn update_input_lock(
    deps: &CoordinationPollDeps,
    cfg: &Config,
    display: &DisplayId,
    local: u8,
    observed: Option<u8>,
    local_selected: bool,
    confirmed_loss: bool,
) {
    let Some(ds) = &deps.direct_switch else {
        return;
    };
    let locks = &ds.input_locks;
    let snapshot = deps.state.snapshot();
    let Some(record) = snapshot.get(display) else {
        return;
    };
    let Some(observed) = observed.filter(|_| !record.contested) else {
        locks.clear_loss(display);
        if record.contested || !record.owned {
            locks.clear_refusal(display);
        }
        return;
    };
    let now = Instant::now();
    if local_selected && record.owned {
        if locks.wake_after_refusal(display, now) {
            let _ = deps
                .ctl_tx
                .send(ControlMsg::InputWake(display.clone()))
                .await;
        }
    } else if !record.owned {
        locks.clear_refusal(display);
    }
    if locks.code(cfg, display) != Some(local) || local_selected {
        locks.clear_loss(display);
    } else if !record.owned
        && !locks.operator_pull_active(display)
        && locks.should_reclaim(cfg, display, observed, confirmed_loss, now)
    {
        let display_id = display;
        tracing::info!(event = "input_lock_enforced", display = %display_id, input = local);
        let _ = ds
            .pull(display.clone(), SwitchReason::InputLock, false)
            .await;
    }
}

/// Look up the per-display knob, query confirmed presence, and either fire
/// the hook immediately, defer to a later poll tick, or fail open.
async fn fire_observed_gain_with_presence_gate(
    deps: &CoordinationPollDeps,
    config: &Config,
    display_id: &DisplayId,
    pending_observed_gain: &mut HashSet<DisplayId>,
    direct_switch: &Arc<DirectSwitchHandle>,
) {
    let knob_enabled = config
        .displays
        .get(&display_id.0)
        .is_some_and(|dc| dc.hooks.observed_gain_requires_presence);
    if !knob_enabled {
        direct_switch.notify_observed_gain(display_id).await;
        return;
    }
    match query_presence_confirmed(&deps.ctl_tx, display_id).await {
        // `None`: no rule drives this display, so there is no presence to
        // gate on and the hook runs as it always has.
        Ok(Some(true) | None) => {
            direct_switch.notify_observed_gain(display_id).await;
        }
        Ok(Some(false)) => {
            tracing::info!(
                event = "observed_gain_deferred",
                display = %display_id,
                reason = "presence_unconfirmed",
            );
            // Defer: re-evaluate on every subsequent poll tick.
            // `drain_pending_observed_gain` fires once presence is
            // confirmed or the display is no longer owned. The
            // `knob_enabled` check there ensures we never re-fire after
            // the operator flips the knob off and reloads.
            pending_observed_gain.insert(display_id.clone());
        }
        Err(PresenceQueryFailed) => {
            tracing::warn!(
                event = "observed_gain_presence_query_failed",
                display = %display_id,
            );
            direct_switch.notify_observed_gain(display_id).await;
        }
    }
}

/// The rules engine gave no answer to a presence query: the control channel
/// is closed, the reply was dropped (a reload discarded the queued query), or
/// the bounded timeout elapsed. Callers fail open and run the hook.
#[derive(Debug, PartialEq, Eq)]
struct PresenceQueryFailed;

/// Ask the rules engine whether a rule driving `display_id` sees confirmed
/// presence. `Ok(None)` means no rule drives the display, which is an answer,
/// not a failure; only a missing reply is `Err`.
async fn query_presence_confirmed(
    ctl_tx: &mpsc::Sender<ControlMsg>,
    display_id: &DisplayId,
) -> Result<Option<bool>, PresenceQueryFailed> {
    let (reply_tx, reply_rx) = oneshot::channel();
    ctl_tx
        .send(ControlMsg::QueryPresenceConfirmed {
            display: display_id.clone(),
            reply: reply_tx,
        })
        .await
        .map_err(|_| PresenceQueryFailed)?;
    match tokio::time::timeout(OBSERVED_GAIN_PRESENCE_QUERY_TIMEOUT, reply_rx).await {
        Ok(Ok(answer)) => Ok(answer),
        Ok(Err(_)) | Err(_) => Err(PresenceQueryFailed),
    }
}

/// On every poll tick, for each display whose gain hook is pending, decide
/// whether to fire-and-clear (owned + presence true/None), stay pending
/// (owned + presence false), or just clear (no longer owned — a contested
/// hold forced not-owned, or a config reload removed the display).
async fn drain_pending_observed_gain(
    deps: &CoordinationPollDeps,
    config: &Config,
    pending_observed_gain: &mut HashSet<DisplayId>,
) {
    if pending_observed_gain.is_empty() {
        return;
    }
    let snapshot = deps.state.snapshot();
    let owned_now: HashSet<DisplayId> = snapshot
        .iter()
        .filter_map(|(display_id, record)| record.owned.then_some(display_id.clone()))
        .collect();
    let to_evaluate: Vec<DisplayId> = pending_observed_gain.iter().cloned().collect();
    for display_id in to_evaluate {
        let Some(dc) = config.displays.get(&display_id.0) else {
            pending_observed_gain.remove(&display_id);
            continue;
        };
        if dc.scope != DisplayScope::Shared {
            pending_observed_gain.remove(&display_id);
            continue;
        }
        if !dc.hooks.observed_gain_requires_presence {
            pending_observed_gain.remove(&display_id);
            continue;
        }
        if deps.direct_switch.as_ref().is_some_and(|ds| {
            ds.input_locks
                .code(config, &display_id)
                .is_some_and(|code| Some(code) != dc.shared_input_code)
                && !ds.input_locks.operator_pull_active(&display_id)
        }) {
            pending_observed_gain.remove(&display_id);
            continue;
        }
        if !owned_now.contains(&display_id) {
            // Contested hold or fresh config reload forced not-owned; the
            // hook must not fire after the panel has been re-claimed by
            // another machine.
            pending_observed_gain.remove(&display_id);
            continue;
        }
        match query_presence_confirmed(&deps.ctl_tx, &display_id).await {
            Ok(Some(true) | None) => {
                if let Some(ref ds) = deps.direct_switch {
                    ds.notify_observed_gain(&display_id).await;
                }
                pending_observed_gain.remove(&display_id);
                tracing::info!(event = "observed_gain_released", display = %display_id);
            }
            Ok(Some(false)) => {
                // Stay pending.
            }
            Err(PresenceQueryFailed) => {
                // Fail open: fire once and clear.
                tracing::warn!(
                    event = "observed_gain_presence_query_failed",
                    display = %display_id,
                );
                if let Some(ref ds) = deps.direct_switch {
                    ds.notify_observed_gain(&display_id).await;
                }
                pending_observed_gain.remove(&display_id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{CoordinationPollDeps, poll_once, spawn};
    use crate::direct_switch::{DirectSwitchHandle, SwitchOutcome, SwitchReason};
    use crate::hooks::{EnvList, HookEngine, HookIoResult, HookRunner};
    use std::collections::{HashMap, HashSet, VecDeque};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use dormant_core::config::schema::{
        AudioConfig, DaemonConfig, DisplayConfig, DisplayScope, NotificationsConfig,
        WatchdogConfig, WearConfig,
    };
    use dormant_core::config::{Config, CoordinationConfig};
    use dormant_core::coordination::{COORD_POLL_FAILING_LOG_INTERVAL, CoordinationHandle};
    use dormant_core::rules::{ControlMsg, ControllerHealth};
    use dormant_core::traits::{CommandSink, InputSourceTarget, PanelState, PowerState};
    use dormant_core::types::{BlankMode, CmdFailure, DisplayId};
    use dormant_core::wear::PanelType;
    use indexmap::IndexMap;
    use tokio::sync::{mpsc, watch};
    use tokio_util::sync::CancellationToken;
    use tracing::field::{Field, Visit};
    use tracing_subscriber::layer::{Context, Layer};
    use tracing_subscriber::prelude::*;

    type TestHarness = (
        watch::Sender<Arc<Config>>,
        watch::Sender<Arc<HashMap<DisplayId, Arc<dyn CommandSink>>>>,
        mpsc::Receiver<ControlMsg>,
        CoordinationHandle,
        CancellationToken,
    );

    type HookedTestHarness = (
        watch::Sender<Arc<Config>>,
        watch::Sender<Arc<HashMap<DisplayId, Arc<dyn CommandSink>>>>,
        CoordinationHandle,
        CancellationToken,
    );

    type HookedTestHarnessWithCtl = TestHarness;

    #[derive(Default)]
    struct ScriptedSink {
        inputs: Mutex<VecDeque<Result<Option<u8>, String>>>,
        command_input: Option<u8>,
        states: Mutex<VecDeque<Option<PanelState>>>,
        reads: Mutex<u32>,
        state_reads: Mutex<u32>,
        reprobes: Mutex<u32>,
        cache_probe: Mutex<Option<CoordinationHandle>>,
        writes: Mutex<u32>,
    }

    impl ScriptedSink {
        fn with_inputs(inputs: impl IntoIterator<Item = Result<Option<u8>, String>>) -> Self {
            Self {
                inputs: Mutex::new(inputs.into_iter().collect()),
                ..Self::default()
            }
        }

        fn with_inputs_and_states(
            inputs: impl IntoIterator<Item = Result<Option<u8>, String>>,
            states: impl IntoIterator<Item = Option<PanelState>>,
        ) -> Self {
            Self {
                inputs: Mutex::new(inputs.into_iter().collect()),
                states: Mutex::new(states.into_iter().collect()),
                ..Self::default()
            }
        }

        fn reads(&self) -> u32 {
            *self.reads.lock().unwrap()
        }

        fn state_reads(&self) -> u32 {
            *self.state_reads.lock().unwrap()
        }

        fn reprobes(&self) -> u32 {
            *self.reprobes.lock().unwrap()
        }

        fn probe_cache(&self, state: CoordinationHandle) {
            *self.cache_probe.lock().unwrap() = Some(state);
        }
    }

    #[async_trait::async_trait]
    impl CommandSink for ScriptedSink {
        async fn blank(&self, _mode: BlankMode) -> Result<(), CmdFailure> {
            Ok(())
        }

        async fn wake(&self) -> Result<(), CmdFailure> {
            Ok(())
        }

        fn controller_health(&self) -> Vec<ControllerHealth> {
            Vec::new()
        }

        async fn read_input_source_sampled(&self) -> Result<Option<u8>, String> {
            *self.reads.lock().unwrap() += 1;
            let _ = self
                .cache_probe
                .lock()
                .unwrap()
                .as_ref()
                .map(CoordinationHandle::snapshot);
            self.inputs
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(Some(0x11)))
        }

        async fn read_input_source(&self) -> Result<Option<u8>, String> {
            Ok(self.command_input)
        }

        async fn reprobe(&self) -> Result<(), String> {
            *self.reprobes.lock().unwrap() += 1;
            Ok(())
        }

        async fn read_state_sampled(&self) -> Option<PanelState> {
            *self.state_reads.lock().unwrap() += 1;
            self.states.lock().unwrap().pop_front().unwrap_or(None)
        }

        async fn write_input_source(&self, _target: InputSourceTarget) -> Result<(), CmdFailure> {
            *self.writes.lock().unwrap() += 1;
            Ok(())
        }
    }

    struct RecordingHookRunner(Arc<Mutex<Vec<String>>>);

    #[async_trait::async_trait]
    impl HookRunner for RecordingHookRunner {
        async fn run_command(
            &self,
            _env: &EnvList,
            argv: &[String],
            _timeout: Duration,
        ) -> HookIoResult {
            self.0.lock().unwrap().push(argv[0].clone());
            Ok(())
        }

        async fn publish_mqtt(
            &self,
            topic: &str,
            payload: &str,
            _timeout: Duration,
        ) -> HookIoResult {
            self.0.lock().unwrap().push(format!("{topic}={payload}"));
            Ok(())
        }
    }

    fn hook_action(label: &str) -> dormant_core::config::HookAction {
        dormant_core::config::HookAction {
            command: Some(vec![label.to_string()]),
            mqtt: None,
            timeout: Duration::from_secs(1),
            blocking: Some(true),
            abort_on_failure: false,
            skip_if_display_awake: false,
        }
    }

    fn hooked_poller(
        cfg: Config,
        sink: Arc<ScriptedSink>,
    ) -> (
        HookedTestHarness,
        Arc<DirectSwitchHandle>,
        Arc<Mutex<Vec<String>>>,
    ) {
        let (config_tx, config_rx) = watch::channel(Arc::new(cfg));
        let display = DisplayId("shared".to_string());
        let executors = HashMap::from([(display.clone(), sink as Arc<dyn CommandSink>)]);
        let (executors_tx, executors_rx) = watch::channel(Arc::new(executors));
        let (ctl_tx, ctl_rx) = mpsc::channel(32);
        let state = CoordinationHandle::new([display]);
        let cancel = CancellationToken::new();
        let commands = Arc::new(Mutex::new(Vec::new()));
        let hooks = Arc::new(HookEngine::with_runner(Arc::new(RecordingHookRunner(
            Arc::clone(&commands),
        ))));
        let handle = Arc::new(DirectSwitchHandle::new(
            executors_rx.clone(),
            config_rx.clone(),
            hooks,
            ctl_tx.clone(),
            Some(state.clone()),
        ));
        let _task = spawn(CoordinationPollDeps {
            config_rx,
            ctl_tx,
            executors_rx,
            state: state.clone(),
            cancel: cancel.clone(),
            direct_switch: Some(Arc::clone(&handle)),
            panel_reader: Arc::new(dormant_displays::connector_panel::SystemConnectorPanelReader),
        });
        // Tests using `hooked_poller` assert the hook fires as it always
        // has. The presence gate defaults to true and the test configs
        // have no rules driving the shared display, so the engine would
        // answer the new presence query with `None`. Stand up a tiny
        // drain task that answers with `None` so the gate fires on the
        // same tick the gain commits, instead of waiting on the
        // 1-second presence-query timeout (the test's `tick()` only
        // advances 6 s of paused time per call). Tests that need
        // scripted answers use `hooked_poller_with_ctl_rx` below.
        let drain_cancel = cancel.clone();
        let mut drain_rx = ctl_rx;
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = drain_cancel.cancelled() => break,
                    msg = drain_rx.recv() => {
                        let Some(msg) = msg else { break; };
                        if let ControlMsg::QueryPresenceConfirmed { reply, .. } = msg {
                            let _ = reply.send(None);
                        }
                    }
                }
            }
        });
        ((config_tx, executors_tx, state, cancel), handle, commands)
    }

    /// Variant of [`hooked_poller`] that exposes the control-channel
    /// receiver so tests can script their own `QueryPresenceConfirmed`
    /// answers. The drain task is replaced with a held receiver — the
    /// test is responsible for answering every query (or accepting the
    /// 1-second timeout fail-open behaviour).
    fn hooked_poller_with_ctl_rx(
        cfg: Config,
        sink: Arc<ScriptedSink>,
    ) -> (
        HookedTestHarnessWithCtl,
        Arc<DirectSwitchHandle>,
        Arc<Mutex<Vec<String>>>,
    ) {
        let (config_tx, config_rx) = watch::channel(Arc::new(cfg));
        let display = DisplayId("shared".to_string());
        let executors = HashMap::from([(display.clone(), sink as Arc<dyn CommandSink>)]);
        let (executors_tx, executors_rx) = watch::channel(Arc::new(executors));
        let (ctl_tx, ctl_rx) = mpsc::channel(32);
        let state = CoordinationHandle::new([display]);
        let cancel = CancellationToken::new();
        let commands = Arc::new(Mutex::new(Vec::new()));
        let hooks = Arc::new(HookEngine::with_runner(Arc::new(RecordingHookRunner(
            Arc::clone(&commands),
        ))));
        let handle = Arc::new(DirectSwitchHandle::new(
            executors_rx.clone(),
            config_rx.clone(),
            hooks,
            ctl_tx.clone(),
            Some(state.clone()),
        ));
        let _task = spawn(CoordinationPollDeps {
            config_rx,
            ctl_tx,
            executors_rx,
            state: state.clone(),
            cancel: cancel.clone(),
            direct_switch: Some(Arc::clone(&handle)),
            panel_reader: Arc::new(dormant_displays::connector_panel::SystemConnectorPanelReader),
        });
        (
            (config_tx, executors_tx, ctl_rx, state, cancel),
            handle,
            commands,
        )
    }

    fn config() -> Config {
        let mut displays = IndexMap::new();
        displays.insert(
            "shared".to_string(),
            DisplayConfig {
                output_panel: None,
                controllers: vec!["ddcci".to_string()],
                scope: DisplayScope::Shared,
                shared_input_code: Some(0x11),
                shared_input_write_code: None,
                shared_peer_input_code: Some(0x12),
                input_lock: None,
                input_lock_topic: None,
                shared_peer_input_write_code: None,
                blank_mode: None,
                degraded_mode: None,
                ladder: Vec::new(),
                screensaver: None,
                output: None,
                ddc_display: None,
                host: None,
                wol_mac: None,
                blank_command: None,
                wake_command: None,
                modes: None,
                ha_url: None,
                blank_service: None,
                blank_data: None,
                wake_service: None,
                wake_data: None,
                command_timeout: Duration::from_secs(5),
                restore_brightness: 80,
                samsung_restore_backlight: 50,
                treat_unreachable_as_blanked: true,
                panel_type: PanelType::Unknown,
                hooks: dormant_core::config::HookSlots::default(),
                power_off_opt_in: false,
                compositor_output: None,
                sampling: None,
            },
        );
        Config {
            coordination: CoordinationConfig {
                poll_interval: Duration::from_secs(6),
                state_poll_interval: Some(Duration::from_secs(30)),
                ..CoordinationConfig::default()
            },
            config_version: 1,
            daemon: DaemonConfig::default(),
            sensors: IndexMap::new(),
            zones: IndexMap::new(),
            displays,
            rules: IndexMap::new(),
            wear: WearConfig::default(),
            notifications: NotificationsConfig::default(),
            watchdog: WatchdogConfig::default(),
            audio: AudioConfig::default(),
            keymap: dormant_core::config::KeymapConfig::default(),
            input_filter: dormant_core::config::InputFilterConfig::default(),
            publish: dormant_core::config::PublishConfig::default(),
        }
    }

    /// A `Config` where the shared display has `shared_peer_input_code = Some(peer)`.
    fn config_with_peer_read(peer: u8) -> Config {
        let mut cfg = config();
        if let Some(dc) = cfg.displays.get_mut("shared") {
            dc.shared_peer_input_code = Some(peer);
        }
        cfg
    }

    /// Like [`setup`] but accepts an explicit [`Config`].
    fn setup_with_config(cfg: Config, sink: Arc<ScriptedSink>) -> TestHarness {
        setup_with_panel_reader(
            cfg,
            sink,
            Arc::new(dormant_displays::connector_panel::SystemConnectorPanelReader),
        )
    }

    fn setup_with_panel_reader(
        cfg: Config,
        sink: Arc<ScriptedSink>,
        panel_reader: Arc<dyn dormant_displays::connector_panel::ConnectorPanelReader>,
    ) -> TestHarness {
        let (config_tx, config_rx) = watch::channel(Arc::new(cfg));
        let display = DisplayId("shared".to_string());
        let executors = HashMap::from([(display.clone(), sink as Arc<dyn CommandSink>)]);
        let (executors_tx, executors_rx) = watch::channel(Arc::new(executors));
        let (ctl_tx, ctl_rx) = mpsc::channel(8);
        let state = CoordinationHandle::new([display]);
        let cancel = CancellationToken::new();
        let _task = spawn(CoordinationPollDeps {
            config_rx,
            ctl_tx,
            executors_rx,
            state: state.clone(),
            cancel: cancel.clone(),
            direct_switch: None,
            panel_reader,
        });
        (config_tx, executors_tx, ctl_rx, state, cancel)
    }

    fn setup(sink: Arc<ScriptedSink>) -> TestHarness {
        let (config_tx, config_rx) = watch::channel(Arc::new(config()));
        let display = DisplayId("shared".to_string());
        let executors = HashMap::from([(display.clone(), sink as Arc<dyn CommandSink>)]);
        let (executors_tx, executors_rx) = watch::channel(Arc::new(executors));
        let (ctl_tx, ctl_rx) = mpsc::channel(8);
        let state = CoordinationHandle::new([display]);
        let cancel = CancellationToken::new();
        let _task = spawn(CoordinationPollDeps {
            config_rx,
            ctl_tx,
            executors_rx,
            state: state.clone(),
            cancel: cancel.clone(),
            direct_switch: None,
            panel_reader: Arc::new(dormant_displays::connector_panel::SystemConnectorPanelReader),
        });
        (config_tx, executors_tx, ctl_rx, state, cancel)
    }

    async fn tick() {
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(6)).await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
    }

    fn mark_shared_owned(state: &CoordinationHandle) {
        state.mark_owned_immediate(&DisplayId("shared".into()), 0x11);
    }

    struct ScriptedPanel {
        found: Mutex<Option<String>>,
        calls: Mutex<u32>,
    }

    impl dormant_displays::connector_panel::ConnectorPanelReader for ScriptedPanel {
        fn identity<'a>(
            &'a self,
            connector: &'a str,
        ) -> dormant_displays::connector_panel::IdentityRead<'a> {
            Box::pin(async move {
                assert_eq!(connector, "HDMI-A-1");
                *self.calls.lock().unwrap() += 1;
                self.found.lock().unwrap().clone()
            })
        }
    }

    fn panel_config() -> Config {
        let mut cfg = config();
        let display = cfg.displays.get_mut("shared").unwrap();
        display.output_panel = Some("AG326UZD".into());
        display.output = Some("HDMI-A-1".into());
        cfg
    }

    #[tokio::test(start_paused = true)]
    async fn panel_mismatch_loses_without_ddc_reads_and_restores() {
        let mut cfg = panel_config();
        cfg.coordination.flap_threshold = 2;
        cfg.displays
            .get_mut("shared")
            .unwrap()
            .shared_peer_input_code = None;
        let confirmations = cfg.coordination.loss_confirmations;
        let panel = Arc::new(ScriptedPanel {
            found: Mutex::new(Some("SAM:TV".into())),
            calls: Mutex::new(0),
        });
        let sink = Arc::new(ScriptedSink::default());
        let (_cfg, _exec, mut ctl, state, cancel) =
            setup_with_panel_reader(cfg, sink.clone(), panel.clone());
        let id = DisplayId("shared".into());
        mark_shared_owned(&state);
        for n in 1..=confirmations {
            tick().await;
            assert_eq!(state.snapshot()[&id].owned, n < confirmations);
            assert!(!state.snapshot()[&id].contested);
        }
        assert_eq!(sink.reads(), 0, "mismatch must skip VCP 0x60");
        assert_eq!(sink.state_reads(), 0);
        assert!(
            !state.has_successful_read(&id),
            "panel identity is not a VCP read"
        );
        assert_eq!(state.snapshot()[&id].input_code, None);
        assert!(matches!(
            ctl.try_recv().unwrap(),
            ControlMsg::OwnershipPoll { .. }
        ));
        *panel.found.lock().unwrap() = Some("AOC:AG326UZD:serial".into());
        for _ in 0..confirmations {
            tick().await;
        }
        assert!(
            state.snapshot()[&id].owned,
            "matching panel reuses local gain path"
        );
        assert_eq!(sink.reads(), confirmations);
        assert!(
            !state.snapshot()[&id].contested,
            "panel replacement is not an input flap"
        );
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn panel_replacement_reports_loss_without_fabricating_input_readback() {
        let capture = EventCapture::default();
        let events = capture.0.clone();
        let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(capture));
        let mut cfg = panel_config();
        cfg.coordination.loss_confirmations = 1;
        let display = cfg.displays.get_mut("shared").unwrap();
        display.compositor_output = Some("HDMI-A-1".into());
        display.output = Some("DP-2".into());
        let panel = Arc::new(ScriptedPanel {
            found: Mutex::new(Some("SAM:TV".into())),
            calls: Mutex::new(0),
        });
        let (_cfg, _exec, mut ctl, state, cancel) =
            setup_with_panel_reader(cfg, Arc::new(ScriptedSink::default()), panel.clone());
        mark_shared_owned(&state);

        tick().await;
        assert_eq!(
            *panel.calls.lock().unwrap(),
            1,
            "the EDID gate must read compositor_output before output"
        );
        assert!(matches!(
            ctl.try_recv(),
            Ok(ControlMsg::OwnershipPoll { .. })
        ));
        let Ok(ControlMsg::PublishDaemonEvent(dormant_core::rules::DaemonEvent::Ownership {
            owned,
            observed_input_code,
            ..
        })) = ctl.try_recv()
        else {
            panic!("panel replacement must publish an ownership event");
        };
        assert!(!owned, "a replacement panel is not owned");
        assert_eq!(
            observed_input_code, None,
            "a replacement is not an input read"
        );
        tick().await;
        assert_eq!(
            count_event(&events.lock().unwrap(), "coord_poll_ok"),
            0,
            "mismatch is not a successful poll"
        );
        assert_eq!(
            count_event(&events.lock().unwrap(), "output_panel_mismatch"),
            1
        );
        assert_eq!(
            count_event(&events.lock().unwrap(), "output_panel_restored"),
            0
        );

        *panel.found.lock().unwrap() = Some("AOC:AG326UZD:serial".into());
        tick().await;
        tick().await;
        assert_eq!(
            count_event(&events.lock().unwrap(), "output_panel_restored"),
            1,
            "restoration is reported only on the edge"
        );
        assert_eq!(
            count_event(&events.lock().unwrap(), "coord_poll_ok"),
            1,
            "steady successful reads do not report recovery"
        );
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn panel_unknown_preserves_readback_and_wake() {
        let cfg = panel_config();
        let confirmations = cfg.coordination.loss_confirmations;
        let panel = Arc::new(ScriptedPanel {
            found: Mutex::new(None),
            calls: Mutex::new(0),
        });
        let sink = Arc::new(ScriptedSink::with_inputs(std::iter::repeat_n(
            Ok(Some(0x12)),
            usize::try_from(confirmations).unwrap(),
        )));
        let (_cfg, _exec, _ctl, state, cancel) = setup_with_panel_reader(cfg, sink.clone(), panel);
        let id = DisplayId("shared".into());
        mark_shared_owned(&state);
        tick().await;
        assert_eq!(sink.reads(), 1, "unknown must still read VCP 0x60");
        assert!(state.snapshot()[&id].owned);
        for _ in 1..confirmations {
            tick().await;
        }
        assert!(!state.snapshot()[&id].owned);
        for _ in 0..confirmations {
            tick().await;
        }
        assert!(state.snapshot()[&id].owned);
        assert_eq!(sink.reads(), confirmations * 2);
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn panel_unconfigured_never_reads_identity() {
        let panel = Arc::new(ScriptedPanel {
            found: Mutex::new(Some("SAM:TV".into())),
            calls: Mutex::new(0),
        });
        let sink = Arc::new(ScriptedSink::default());
        let (_cfg, _exec, _ctl, _state, cancel) =
            setup_with_panel_reader(config(), sink.clone(), panel.clone());
        tick().await;
        assert_eq!(*panel.calls.lock().unwrap(), 0);
        assert_eq!(sink.reads(), 1);
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn cold_start_unusable_reads_keep_not_owned_until_local_read_is_confirmed() {
        let cfg = config();
        let confirmations = cfg.coordination.loss_confirmations;
        let sink = Arc::new(ScriptedSink::with_inputs([
            Err("no readback".to_string()),
            Ok(Some(0x99)),
        ]));
        let (_config_tx, _executors_tx, mut ctl_rx, state, cancel) = setup_with_config(cfg, sink);
        let display = DisplayId("shared".into());
        for _ in 0..2 {
            tick().await;
            assert!(
                !state.snapshot()[&display].owned,
                "unusable reads cannot grant ownership"
            );
            assert!(!state.has_successful_read(&display));
            assert!(ctl_rx.try_recv().is_err());
        }
        for _ in 1..confirmations {
            tick().await;
            assert!(!state.snapshot()[&display].owned);
            assert!(ctl_rx.try_recv().is_err());
        }
        tick().await;
        assert!(state.snapshot()[&display].owned);
        assert!(
            matches!(ctl_rx.try_recv(), Ok(ControlMsg::OwnershipPoll { display: id }) if id == display)
        );
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn successful_other_input_changes_false_and_pokes_once() {
        // Default `loss_confirmations = 3` requires three agreeing "not mine"
        // readings before the verdict commits — issue #134 debounce.
        // peer_read = 0x12 configured so 0x12 is a known peer code (unknown
        // codes are treated as transport failures — issue #138 Fix B).
        let cfg = config_with_peer_read(0x12);
        let sink = Arc::new(ScriptedSink::with_inputs([
            Ok(Some(0x12)),
            Ok(Some(0x12)),
            Ok(Some(0x12)),
        ]));
        let (_config_tx, _executors_tx, mut ctl_rx, state, cancel) = setup_with_config(cfg, sink);
        mark_shared_owned(&state);
        tick().await;
        tick().await;
        tick().await;
        assert!(matches!(
            ctl_rx.recv().await,
            Some(ControlMsg::OwnershipPoll { .. })
        ));
        // Drain the trailing PublishDaemonEvent(Ownership).
        assert!(matches!(
            ctl_rx.try_recv(),
            Ok(ControlMsg::PublishDaemonEvent(
                dormant_core::rules::DaemonEvent::Ownership { .. }
            ))
        ));
        assert!(ctl_rx.try_recv().is_err());
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn second_same_verdict_success_does_not_poke_again() {
        // First transition reads as committed; second transition's already-stable
        // not-mine reading must NOT re-fire (test the "stays false" half).
        // peer_read = 0x12 configured (unknown codes treated as failures — Fix B).
        let cfg = config_with_peer_read(0x12);
        let sink = Arc::new(ScriptedSink::with_inputs([
            Ok(Some(0x12)),
            Ok(Some(0x12)),
            Ok(Some(0x12)),
            Ok(Some(0x12)),
        ]));
        let (_config_tx, _executors_tx, mut ctl_rx, state, cancel) = setup_with_config(cfg, sink);
        mark_shared_owned(&state);
        tick().await;
        tick().await;
        tick().await; // third tick: loss confirmed, OwnershipPoll + PublishDaemonEvent sent
        assert!(matches!(
            ctl_rx.recv().await,
            Some(ControlMsg::OwnershipPoll { .. })
        ));
        // Drain the trailing PublishDaemonEvent before the next tick.
        assert!(matches!(
            ctl_rx.recv().await,
            Some(ControlMsg::PublishDaemonEvent(
                dormant_core::rules::DaemonEvent::Ownership { .. }
            ))
        ));
        tick().await; // fourth tick: already not owned, no further poke
        assert!(ctl_rx.try_recv().is_err());
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn each_shared_display_polls_independently() {
        let failing = Arc::new(ScriptedSink::with_inputs([Err("unavailable".to_string())]));
        let healthy = Arc::new(ScriptedSink::default());
        let (config_tx, executors_tx, mut ctl_rx, state, cancel) = setup(failing);
        state.reconcile_shared([
            DisplayId("shared".to_string()),
            DisplayId("healthy".to_string()),
        ]);
        let mut config = (**config_tx.borrow()).clone();
        let healthy_config = config.displays["shared"].clone();
        config
            .displays
            .insert("healthy".to_string(), healthy_config);
        config_tx.send_replace(Arc::new(config));
        let mut executors = (*executors_tx.borrow()).as_ref().clone();
        executors.insert(
            DisplayId("healthy".to_string()),
            healthy as Arc<dyn CommandSink>,
        );
        executors_tx.send_replace(Arc::new(executors));
        tokio::task::yield_now().await;
        tick().await;
        tick().await;
        tick().await;
        assert!(matches!(
            ctl_rx.recv().await,
            Some(ControlMsg::OwnershipPoll { display }) if display == DisplayId("healthy".to_string())
        ));
        assert!(!state.snapshot()[&DisplayId("shared".to_string())].owned);
        assert!(state.snapshot()[&DisplayId("healthy".to_string())].owned);
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn poll_interval_change_via_config_reload_applies() {
        let sink = Arc::new(ScriptedSink::with_inputs([Ok(Some(0x11)), Ok(Some(0x11))]));
        let (config_tx, _executors_tx, _ctl_rx, _state, cancel) = setup(sink.clone());
        tick().await;
        assert_eq!(sink.reads(), 1);
        let mut config = (**config_tx.borrow()).clone();
        config.coordination.poll_interval = Duration::from_secs(3);
        config_tx.send_replace(Arc::new(config));
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::task::yield_now().await;
        assert_eq!(sink.reads(), 1);
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(sink.reads(), 2);
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn transient_error_holds_false_and_does_not_poke() {
        // Three not-mine readings commit a loss; the error then holds it
        // through the existing hold-last-verdict path. No OwnershipPoll re-poke
        // after the loss commit, no extra pokes across the failure.
        let sink = Arc::new(ScriptedSink::with_inputs([
            Ok(Some(0x12)),
            Ok(Some(0x12)),
            Ok(Some(0x12)),
            Err(dormant_displays::vcp_ops::INPUT_SOURCE_SKIPPED.to_string()),
        ]));
        let (_config_tx, _executors_tx, mut ctl_rx, state, cancel) = setup(sink);
        mark_shared_owned(&state);
        tick().await;
        tick().await;
        tick().await;
        assert!(matches!(
            ctl_rx.recv().await,
            Some(ControlMsg::OwnershipPoll { .. })
        ));
        // Drain the trailing PublishDaemonEvent before the error tick.
        assert!(matches!(
            ctl_rx.recv().await,
            Some(ControlMsg::PublishDaemonEvent(
                dormant_core::rules::DaemonEvent::Ownership { .. }
            ))
        ));
        tick().await; // error after loss commit — verdict held, no poke
        assert!(!state.snapshot()[&DisplayId("shared".to_string())].owned);
        assert!(ctl_rx.try_recv().is_err());
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn recovery_success_logs_ok_and_resets_failures() {
        // loss_confirmations default 3: a stray failure mid-sequence never
        // commits a loss. The recovery tick still emits coord_poll_ok because
        // it lands after a failure.
        let sink = Arc::new(ScriptedSink::with_inputs([
            Ok(Some(0x12)),
            Err("transient".to_string()),
            Ok(Some(0x12)),
            Ok(Some(0x12)),
        ]));
        let (_config_tx, _executors_tx, _ctl_rx, state, cancel) = setup(sink);
        tick().await;
        tick().await;
        tick().await;
        tick().await;
        assert_eq!(
            state.snapshot()[&DisplayId("shared".to_string())].consecutive_failures,
            0
        );
        cancel.cancel();
        let events = captured_events(
            [Ok(Some(0x12)), Err("transient".to_string()), Ok(Some(0x12))],
            3,
        )
        .await;
        assert_eq!(count_event(&events, "coord_poll_ok"), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn sustained_failures_trigger_one_reprobe_then_recover() {
        let capture = EventCapture::default();
        let events = capture.0.clone();
        let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(capture));
        let sink = Arc::new(ScriptedSink::with_inputs([
            Err("hotplugged".to_string()),
            Err("hotplugged".to_string()),
            Err("hotplugged".to_string()),
            Ok(Some(0x11)),
        ]));
        let (_config_tx, _executors_tx, _ctl_rx, state, cancel) = setup(sink.clone());
        for _ in 0..4 {
            tick().await;
        }

        assert_eq!(sink.reprobes(), 1);
        assert_eq!(
            state.snapshot()[&DisplayId("shared".to_string())].consecutive_failures,
            0
        );
        assert_eq!(count_event(&events.lock().unwrap(), "coord_poll_ok"), 1);
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn unknown_reads_do_not_prime_reprobe_for_first_read_error() {
        let sink = Arc::new(ScriptedSink::with_inputs([
            Ok(Some(0x13)),
            Ok(Some(0x13)),
            Err("i2c: Input/output error".to_string()),
        ]));
        let (_config_tx, _executors_tx, _ctl_rx, state, cancel) =
            setup_with_config(config_with_peer_read(0x12), sink.clone());
        for _ in 0..3 {
            tick().await;
        }

        assert_eq!(sink.reads(), 3);
        assert_eq!(sink.reprobes(), 0, "unknown reads must not prime a reprobe");
        assert_eq!(
            state.snapshot()[&DisplayId("shared".to_string())].consecutive_failures,
            1
        );
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn skipped_read_leaves_failure_streak_unchanged() {
        let sink = Arc::new(ScriptedSink::with_inputs([
            Err("i2c: Input/output error".to_string()),
            Err(dormant_displays::vcp_ops::INPUT_SOURCE_SKIPPED.to_string()),
        ]));
        let (_config_tx, _executors_tx, _ctl_rx, state, cancel) = setup(sink.clone());
        tick().await;
        tick().await;

        assert_eq!(sink.reads(), 2);
        assert_eq!(
            state.snapshot()[&DisplayId("shared".to_string())].consecutive_failures,
            1,
            "a skipped read must not change the existing failure streak"
        );
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn skipped_read_does_not_trigger_reprobe_at_threshold() {
        let sink = Arc::new(ScriptedSink::with_inputs([
            Err("i2c: Input/output error".to_string()),
            Err("i2c: Input/output error".to_string()),
            Err(dormant_displays::vcp_ops::INPUT_SOURCE_SKIPPED.to_string()),
        ]));
        let (_config_tx, _executors_tx, _ctl_rx, _state, cancel) = setup(sink.clone());
        for _ in 0..3 {
            tick().await;
        }

        assert_eq!(sink.reads(), 3);
        assert_eq!(
            sink.reprobes(),
            0,
            "a skipped read must not trigger reprobe"
        );
        cancel.cancel();
    }

    async fn poll_stale_switch_cache(input: u8) -> (Arc<DirectSwitchHandle>, HookedTestHarness) {
        let sink = Arc::new(ScriptedSink {
            command_input: Some(input),
            ..ScriptedSink::with_inputs([
                Ok(Some(input)),
                Ok(Some(0x13)),
                Err(dormant_displays::vcp_ops::INPUT_SOURCE_SKIPPED.to_string()),
            ])
        });
        let mut cfg = config();
        cfg.coordination.loss_confirmations = 1;
        cfg.displays["shared"].shared_peer_input_write_code = Some(0x12);
        let (harness, handle, _) = hooked_poller(cfg, sink.clone());
        for _ in 0..3 {
            tick().await;
        }
        assert_eq!(sink.reads(), 3);
        (handle, harness)
    }

    #[tokio::test(start_paused = true)]
    async fn pull_rejects_cached_local_after_unknown_then_skip() {
        let (handle, (_config_tx, _executors_tx, state, cancel)) =
            poll_stale_switch_cache(0x11).await;
        let display = DisplayId("shared".to_string());
        assert!(state.snapshot()[&display].owned);
        assert_eq!(
            handle.pull(display, SwitchReason::Cli, false).await,
            SwitchOutcome::Switched,
            "stale cache must not enter the already-local fast path"
        );
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn push_rejects_cached_peer_after_unknown_then_skip() {
        let (handle, (_config_tx, _executors_tx, state, cancel)) =
            poll_stale_switch_cache(0x12).await;
        let display = DisplayId("shared".to_string());
        assert!(!state.snapshot()[&display].owned);
        assert_eq!(
            handle.push(display, SwitchReason::Cli, false).await,
            SwitchOutcome::Switched,
            "stale cache must not enter the already-peer fast path"
        );
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn reprobe_waits_for_configured_failure_threshold() {
        let mut cfg = config();
        cfg.coordination.reprobe_failure_threshold = 5;
        let sink = Arc::new(ScriptedSink::with_inputs(
            std::iter::repeat_with(|| Err("unreachable".to_string())).take(5),
        ));
        let (_config_tx, _executors_tx, _ctl_rx, state, cancel) =
            setup_with_config(cfg, sink.clone());

        for _ in 0..4 {
            tick().await;
        }
        assert_eq!(sink.reprobes(), 0);
        assert_eq!(
            state.snapshot()[&DisplayId("shared".to_string())].consecutive_failures,
            4
        );

        tick().await;
        assert_eq!(sink.reprobes(), 1);
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn dead_panel_reprobe_uses_bounded_backoff() {
        let sink = Arc::new(ScriptedSink::with_inputs(
            std::iter::repeat_with(|| Err("unreachable".to_string())).take(40),
        ));
        let (_config_tx, _executors_tx, _ctl_rx, _state, cancel) = setup(sink.clone());
        for _ in 0..40 {
            tick().await;
        }

        // At 6s polls, attempts land at 18s, 78s, and 198s (30s → 60s →
        // 120s), rather than every 30s forever.
        assert_eq!(sink.reprobes(), 3);
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn reprobe_is_eligible_at_the_exact_interval_boundary() {
        let cfg = config();
        let id = DisplayId("shared".into());
        let sink = ScriptedSink::default();
        let mut state = HashMap::new();
        let failures = cfg.coordination.reprobe_failure_threshold;
        super::maybe_reprobe(&id, &sink, &cfg, failures, &mut state).await;
        let interval = state[&id].next_interval;

        tokio::time::advance(interval.checked_sub(Duration::from_millis(1)).unwrap()).await;
        super::maybe_reprobe(&id, &sink, &cfg, failures, &mut state).await;
        assert_eq!(sink.reprobes(), 1);
        tokio::time::advance(Duration::from_millis(1)).await;
        super::maybe_reprobe(&id, &sink, &cfg, failures, &mut state).await;
        assert_eq!(
            sink.reprobes(),
            2,
            "reprobe is allowed when backoff expires"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn successful_read_resets_reprobe_backoff_to_floor() {
        let sink = Arc::new(ScriptedSink::with_inputs([
            Err("hotplugged".to_string()),
            Err("hotplugged".to_string()),
            Err("hotplugged".to_string()),
            Ok(Some(0x11)),
            Err("hotplugged".to_string()),
            Err("hotplugged".to_string()),
            Err("hotplugged".to_string()),
            Ok(Some(0x11)),
        ]));
        let (_config_tx, _executors_tx, _ctl_rx, state, cancel) = setup(sink.clone());
        for _ in 0..8 {
            tick().await;
        }

        assert_eq!(sink.reprobes(), 1);
        assert_eq!(
            state.snapshot()[&DisplayId("shared".to_string())].consecutive_failures,
            0
        );
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn flapping_panel_preserves_reprobe_interval_gate_across_recovery() {
        let sink = Arc::new(ScriptedSink::with_inputs((0..48).map(|tick| {
            if tick % 4 == 3 {
                Ok(Some(0x11))
            } else {
                Err("hotplugged".to_string())
            }
        })));
        let (_config_tx, _executors_tx, _ctl_rx, state, cancel) = setup(sink.clone());
        let mut failures = Vec::new();
        for _ in 0..48 {
            tick().await;
            failures.push(state.snapshot()[&DisplayId("shared".to_string())].consecutive_failures);
        }

        assert_eq!(sink.reads(), 48);
        assert_eq!(sink.reprobes(), 6);
        assert_eq!(&failures[..4], &[1, 2, 3, 0]);
        assert!(
            failures
                .as_chunks::<4>()
                .0
                .iter()
                .all(|chunk| chunk == &[1, 2, 3, 0])
        );
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn repeated_failures_use_named_thirty_second_interval() {
        assert_eq!(COORD_POLL_FAILING_LOG_INTERVAL, Duration::from_secs(30));
        let failures = || std::iter::repeat_with(|| Err("transient".to_string()));
        let first_window = captured_events(failures().take(5), 5).await;
        assert_eq!(count_event(&first_window, "coord_poll_failing"), 1);
        let full_window = captured_events(failures().take(12), 12).await;
        assert_eq!(count_event(&full_window, "coord_poll_failing"), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn poller_never_holds_cache_lock_across_read() {
        let sink = Arc::new(ScriptedSink::with_inputs([Ok(Some(0x11))]));
        let (_config_tx, _executors_tx, _ctl_rx, state, cancel) = setup(sink.clone());
        sink.probe_cache(state);
        tokio::time::timeout(Duration::from_secs(7), tick())
            .await
            .expect("reader can acquire the cache lock");
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn poll_during_generation_swap_skips_empty_executor_window_then_recovers() {
        let sink = Arc::new(ScriptedSink::with_inputs([Ok(Some(0x11))]));
        let (_config_tx, executors_tx, _ctl_rx, _state, cancel) = setup(sink.clone());
        executors_tx.send_replace(Arc::new(HashMap::new()));
        tick().await;
        assert_eq!(sink.reads(), 0);
        let display = DisplayId("shared".to_string());
        executors_tx.send_replace(Arc::new(HashMap::from([(
            display,
            sink.clone() as Arc<dyn CommandSink>,
        )])));
        tick().await;
        assert_eq!(sink.reads(), 1);
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn state_read_skipped_until_state_poll_interval_elapses() {
        // poll_interval = 6s, state_poll_interval = 30s. VCP 0x60 (input) is read
        // every tick; panel-state reads happen on the first tick and again once
        // 30s have elapsed since the last state read.
        let panel = PanelState {
            power: Some(PowerState::On),
            brightness: Some(50),
        };
        let sink = Arc::new(ScriptedSink::with_inputs_and_states(
            std::iter::repeat_n(Ok(Some(0x11)), 6),
            [Some(panel.clone()), Some(panel.clone())],
        ));
        let (_config_tx, _executors_tx, _ctl_rx, state, cancel) = setup(sink.clone());
        let shared = DisplayId("shared".to_string());
        tick().await; // t=6s: first tick, due
        assert_eq!(sink.reads(), 1);
        assert_eq!(sink.state_reads(), 1);
        assert_eq!(state.snapshot()[&shared].panel_state, Some(panel.clone()));
        // t=12,18,24,30s: state_poll_interval (30s) not yet elapsed since t=6s.
        for _ in 0..4 {
            tick().await;
        }
        assert_eq!(sink.reads(), 5);
        assert_eq!(
            sink.state_reads(),
            1,
            "state read skipped below state_poll_interval"
        );
        // Non-due ticks preserve the last panel_state from the verdict-cache
        // snapshot — it does NOT reset to None between state reads.
        assert_eq!(
            state.snapshot()[&shared].panel_state,
            Some(panel.clone()),
            "panel_state preserved across non-due ticks"
        );
        // t=36s: 36s - 6s = 30s >= state_poll_interval → due again.
        tick().await;
        assert_eq!(sink.reads(), 6, "0x60 read every tick");
        assert_eq!(
            sink.state_reads(),
            2,
            "state read after state_poll_interval elapsed"
        );
        // Ownership is fed every tick: six successful 0x60 reads, all matching
        // the expected 0x11, so the display stays owned with no failures.
        let record = &state.snapshot()[&shared];
        assert!(record.owned);
        assert!(record.has_successful_input_read);
        assert_eq!(record.consecutive_failures, 0);
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn failed_state_read_retries_on_the_next_poll_tick() {
        let panel = PanelState {
            power: Some(PowerState::On),
            brightness: Some(50),
        };
        let sink = Arc::new(ScriptedSink::with_inputs_and_states(
            [Ok(Some(0x11)), Ok(Some(0x11))],
            [None, Some(panel.clone())],
        ));
        let (_config_tx, _executors_tx, _ctl_rx, state, cancel) = setup(sink.clone());
        let shared = DisplayId("shared".to_string());

        tick().await;
        assert_eq!(sink.state_reads(), 1, "first due state read fails");
        assert_eq!(state.snapshot()[&shared].panel_state, None);

        tick().await;
        assert_eq!(
            sink.state_reads(),
            2,
            "a failed state read must retry on the next poll tick"
        );
        assert_eq!(state.snapshot()[&shared].panel_state, Some(panel));
        cancel.cancel();
    }

    struct EventVisitor {
        event: Option<String>,
        fields: Vec<String>,
    }

    impl Visit for EventVisitor {
        fn record_str(&mut self, field: &Field, value: &str) {
            if field.name() == "event" {
                self.event = Some(value.to_string());
            } else {
                self.fields.push(format!("{}={value}", field.name()));
            }
        }

        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.fields.push(format!("{}={value:?}", field.name()));
        }
    }

    #[derive(Clone, Default)]
    struct EventCapture(Arc<Mutex<Vec<String>>>);

    impl<S: tracing::Subscriber> Layer<S> for EventCapture {
        fn on_event(&self, event: &tracing::Event<'_>, _context: Context<'_, S>) {
            let mut visitor = EventVisitor {
                event: None,
                fields: Vec::new(),
            };
            event.record(&mut visitor);
            if let Some(event) = visitor.event {
                self.0
                    .lock()
                    .unwrap()
                    .push(format!("{event} {}", visitor.fields.join(" ")));
            }
        }
    }

    fn count_event(events: &[String], expected: &str) -> usize {
        events
            .iter()
            .filter(|event| event.split_whitespace().next() == Some(expected))
            .count()
    }

    struct ScriptedSignal(Option<bool>);

    impl dormant_displays::connector_panel::ConnectorPanelReader for ScriptedSignal {
        fn identity<'a>(
            &'a self,
            _connector: &'a str,
        ) -> dormant_displays::connector_panel::IdentityRead<'a> {
            Box::pin(async { None })
        }

        fn signal_active<'a>(
            &'a self,
            connector: &'a str,
        ) -> dormant_displays::connector_panel::SignalRead<'a> {
            Box::pin(async move {
                assert_eq!(connector, "DP-6");
                self.0
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn ownership_logs_report_local_signal() {
        for (connector, signal, expected) in [
            (Some("DP-6"), Some(true), "on"),
            (Some("DP-6"), Some(false), "off"),
            (Some("DP-6"), None, "unknown"),
            (None, Some(true), "unknown"),
        ] {
            let capture = EventCapture::default();
            let events = capture.0.clone();
            let _guard =
                tracing::subscriber::set_default(tracing_subscriber::registry().with(capture));
            let mut cfg = config();
            cfg.displays.get_mut("shared").unwrap().compositor_output =
                connector.map(str::to_owned);
            let inputs = [0x11, 0x11, 0x11, 0x12, 0x11, 0x11, 0x11, 0x12, 0x12, 0x12];
            let sink = Arc::new(ScriptedSink::with_inputs(inputs.map(|code| Ok(Some(code)))));
            let (_config_tx, _executors_tx, _ctl_rx, _state, cancel) =
                setup_with_panel_reader(cfg, sink, Arc::new(ScriptedSignal(signal)));
            let _cancel = cancel.drop_guard();
            for _ in inputs {
                tick().await;
            }

            let events = events.lock().unwrap();
            for (event, count) in [
                ("coord_ownership_changed", 2),
                ("coord_ownership_returned", 1),
            ] {
                let values: Vec<_> = events
                    .iter()
                    .filter_map(|line| line.strip_prefix(event)?.strip_prefix(' '))
                    .map(|fields| {
                        fields
                            .split_whitespace()
                            .find_map(|field| field.strip_prefix("local_signal="))
                    })
                    .collect();
                assert_eq!(
                    values,
                    vec![Some(expected); count],
                    "{event} must log local_signal={expected}"
                );
            }
        }
    }

    async fn captured_events(
        inputs: impl IntoIterator<Item = Result<Option<u8>, String>>,
        ticks: u8,
    ) -> Vec<String> {
        let capture = EventCapture::default();
        let sink = Arc::new(ScriptedSink::with_inputs(inputs));
        let events = capture.0.clone();
        let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(capture));
        let (config_tx, config_rx) = watch::channel(Arc::new(config()));
        let display = DisplayId("shared".to_string());
        let executors = HashMap::from([(display.clone(), sink as Arc<dyn CommandSink>)]);
        let (executors_tx, executors_rx) = watch::channel(Arc::new(executors));
        let (ctl_tx, _ctl_rx) = mpsc::channel(64);
        let deps = CoordinationPollDeps {
            panel_reader: Arc::new(dormant_displays::connector_panel::SystemConnectorPanelReader),
            config_rx,
            ctl_tx,
            executors_rx,
            state: CoordinationHandle::new([display]),
            cancel: CancellationToken::new(),
            direct_switch: None,
        };
        let mut last_failing_log = HashMap::new();
        let mut unknown_code_log = HashMap::new();
        let mut last_state_read = HashMap::new();
        let mut reprobe_state = HashMap::new();
        let mut pending_observed_gain = HashSet::new();
        let mut panel_mismatches = HashSet::new();
        for _ in 0..ticks {
            tokio::time::advance(Duration::from_secs(6)).await;
            poll_once(
                &deps,
                &mut last_failing_log,
                &mut unknown_code_log,
                &mut last_state_read,
                &mut reprobe_state,
                &mut pending_observed_gain,
                &mut panel_mismatches,
            )
            .await;
        }
        drop((config_tx, executors_tx));
        events.lock().unwrap().clone()
    }

    /// Like [`captured_events`] but with an explicit [`Config`] for tests
    /// that need configured peer codes.
    async fn captured_events_with_config(
        cfg: Config,
        inputs: impl IntoIterator<Item = Result<Option<u8>, String>>,
        ticks: u8,
    ) -> Vec<String> {
        let capture = EventCapture::default();
        let sink = Arc::new(ScriptedSink::with_inputs(inputs));
        let events = capture.0.clone();
        let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(capture));
        let poll_interval = cfg.coordination.poll_interval;
        let (config_tx, config_rx) = watch::channel(Arc::new(cfg));
        let display = DisplayId("shared".to_string());
        let executors = HashMap::from([(display.clone(), sink as Arc<dyn CommandSink>)]);
        let (executors_tx, executors_rx) = watch::channel(Arc::new(executors));
        let (ctl_tx, _ctl_rx) = mpsc::channel(64);
        let deps = CoordinationPollDeps {
            panel_reader: Arc::new(dormant_displays::connector_panel::SystemConnectorPanelReader),
            config_rx,
            ctl_tx,
            executors_rx,
            state: CoordinationHandle::new([display]),
            cancel: CancellationToken::new(),
            direct_switch: None,
        };
        let mut last_failing_log = HashMap::new();
        mark_shared_owned(&deps.state);
        let mut unknown_code_log = HashMap::new();
        let mut last_state_read = HashMap::new();
        let mut reprobe_state = HashMap::new();
        let mut pending_observed_gain = HashSet::new();
        let mut panel_mismatches = HashSet::new();
        for _ in 0..ticks {
            tokio::time::advance(poll_interval).await;
            poll_once(
                &deps,
                &mut last_failing_log,
                &mut unknown_code_log,
                &mut last_state_read,
                &mut reprobe_state,
                &mut pending_observed_gain,
                &mut panel_mismatches,
            )
            .await;
        }
        drop((config_tx, executors_tx));
        events.lock().unwrap().clone()
    }

    #[tokio::test(start_paused = true)]
    async fn emits_literal_coord_poll_ok_event_field() {
        assert!(
            captured_events([Ok(Some(0x11))], 1)
                .await
                .iter()
                .any(|event| event.starts_with("coord_poll_ok "))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn emits_literal_coord_poll_failing_event_field() {
        assert!(
            captured_events([Err("failed".to_string()), Err("failed".to_string())], 2)
                .await
                .iter()
                .any(|event| event.starts_with("coord_poll_failing "))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn skipped_read_does_not_emit_coord_poll_failing() {
        let events = captured_events(
            [
                Err("i2c: Input/output error".to_string()),
                Err(dormant_displays::vcp_ops::INPUT_SOURCE_SKIPPED.to_string()),
            ],
            2,
        )
        .await;
        assert_eq!(
            count_event(&events, "coord_poll_failing"),
            0,
            "a skipped read must not emit coord_poll_failing: {events:?}"
        );
        assert_eq!(count_event(&events, "coord_poll_skipped"), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn unknown_input_codes_log_at_most_once_per_interval_with_every_code_seen() {
        // Ticks are 6 s apart (t = 6, 12, ... 84 s) and the interval is 30 s.
        // Local is 0x11 and peer is 0x12, so 15, 16 and 20 are unknown.
        // A known code between unknown reads does not reset the limit: a
        // panel without a signal alternates scanned and real inputs.
        let events = captured_events(
            [
                15, 16, 0x11, 15, 16, 15, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 20,
            ]
            .into_iter()
            .map(|code| Ok(Some(code))),
            14,
        )
        .await;
        let unknown: Vec<_> = events
            .iter()
            .filter(|event| event.starts_with("coord_poll_unknown_code "))
            .collect();
        assert_eq!(unknown.len(), 3, "{unknown:?}");
        // t = 6: first unknown read.
        assert!(
            unknown[0].contains("observed=15 codes=15 unknown_reads=1"),
            "{unknown:?}"
        );
        // t = 36: the reads at 12, 24, 30 and 36 s.
        assert!(
            unknown[1].contains("observed=15 codes=15,16 unknown_reads=4"),
            "{unknown:?}"
        );
        // t = 84: only the new code; earlier codes were already logged.
        assert!(
            unknown[2].contains("observed=20 codes=20 unknown_reads=1"),
            "{unknown:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn poll_failures_log_kind_and_error_detail() {
        for (input, expected) in [
            (Err("i2c: Input/output error".to_string()), "kind=error"),
            (Ok(None), "kind=no_readback"),
        ] {
            let events = captured_events(std::iter::repeat_n(input, 2), 2).await;
            let failing = events
                .iter()
                .find(|event| event.starts_with("coord_poll_failing "))
                .unwrap();
            assert!(failing.contains(expected), "{failing}");
            if expected == "kind=error" {
                assert!(failing.contains("i2c: Input/output error"), "{failing}");
            } else {
                assert!(failing.contains("error="), "{failing}");
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn emits_literal_coord_ownership_changed_event_field() {
        // Issue #134: `loss_confirmations = 3` requires three agreeing
        // not-mine readings before the verdict commits and the literal
        // `coord_ownership_changed` event fires.
        assert!(
            captured_events_with_config(config(), [0x12; 3].map(|code| Ok(Some(code))), 3)
                .await
                .iter()
                .any(|event| event.starts_with("coord_ownership_changed "))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn emits_literal_coord_poll_disagreement_event_field() {
        // Two consecutive successful observations with different known codes
        // disagree; the literal `coord_poll_disagreement` event must fire so
        // the operator sees the bus returning inconsistent values.
        // peer_read = 0x12 makes 0x12 a known not-mine code so the disagreement
        // path engages (unknown codes are treated as transport failures —
        // issue #138 Fix B).
        assert!(
            captured_events_with_config(
                config_with_peer_read(0x12),
                [Ok(Some(0x11)), Ok(Some(0x12))],
                2,
            )
            .await
            .iter()
            .any(|event| event.starts_with("coord_poll_disagreement "))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn emits_literal_coord_ownership_loss_deferred_event_field() {
        // One stray not-mine reading under `loss_confirmations = 3` is
        // deferred; the literal `coord_ownership_loss_deferred` event must
        // surface the pending count for operator visibility.
        // peer_read = 0x12 configured so the not-mine code enters the
        // debounce (unknown codes are treated as failures — Fix B).
        assert!(
            captured_events_with_config(
                config_with_peer_read(0x12),
                [Ok(Some(0x11)), Ok(Some(0x12))],
                2,
            )
            .await
            .iter()
            .any(|event| event.starts_with("coord_ownership_loss_deferred "))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn emits_coord_ownership_contested_once_for_a_slow_flap() {
        let mut inputs = Vec::new();
        for observed in [0x12, 0x11, 0x12, 0x11, 0x12, 0x11, 0x12, 0x11] {
            for _ in 0..3 {
                inputs.push(Ok(Some(observed)));
            }
        }

        let mut cfg = config();
        cfg.coordination.poll_interval = Duration::from_secs(2);
        let events = captured_events_with_config(cfg, inputs, 24).await;
        assert_eq!(count_event(&events, "coord_ownership_contested"), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn emits_coord_ownership_settled_after_the_quiet_window() {
        let mut cfg = config();
        cfg.coordination.flap_threshold = 2;
        cfg.coordination.flap_settle = Duration::from_secs(6);
        let events = captured_events_with_config(
            cfg,
            [
                Ok(Some(0x12)),
                Ok(Some(0x12)),
                Ok(Some(0x12)),
                Ok(Some(0x11)),
                Ok(Some(0x11)),
                Ok(Some(0x11)),
                Ok(Some(0x11)),
            ],
            7,
        )
        .await;
        assert_eq!(count_event(&events, "coord_ownership_settled"), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn configured_flap_window_expires_old_transitions() {
        let mut cfg = config();
        cfg.coordination.loss_confirmations = 2;
        cfg.coordination.flap_threshold = 2;
        cfg.coordination.flap_window = Duration::from_secs(12);
        let script = [
            (0x12, true, false),
            (0x12, false, false),
            (0x12, false, false),
            (0x11, false, false),
            (0x11, true, false),
            (0x12, true, false),
            (0x12, false, true),
        ];
        let sink = Arc::new(ScriptedSink::with_inputs(
            script.map(|(code, _, _)| Ok(Some(code))),
        ));
        let (_cfg, _exec, _ctl, state, cancel) = setup_with_config(cfg, sink);
        let id = DisplayId("shared".into());
        mark_shared_owned(&state);

        for (index, (_, owned, contested)) in script.into_iter().enumerate() {
            tick().await;
            let elapsed = (index + 1) * 6;
            let snapshot = state.snapshot();
            assert_eq!(
                snapshot[&id].contested, contested,
                "only transitions within the last 12 seconds count, including the boundary (t={elapsed}s)"
            );
            assert_eq!(
                snapshot[&id].owned, owned,
                "gain and loss each require two reads (t={elapsed}s)"
            );
        }
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn contested_readback_change_reports_both_raw_codes_once() {
        let mut cfg = config();
        cfg.coordination.loss_confirmations = 1;
        cfg.coordination.flap_threshold = 2;
        let events = captured_events_with_config(
            cfg,
            [0x12, 0x11, 0x11, 0x12, 0x12, 0x11, 0x11].map(|code| Ok(Some(code))),
            7,
        )
        .await;
        let changes: Vec<_> = events
            .iter()
            .filter(|event| event.starts_with("coord_contested_readback_changed "))
            .collect();
        assert_eq!(
            changes.len(),
            2,
            "each changed raw readback during the hold must log exactly once: {changes:?}"
        );
        for (event, expected) in changes.into_iter().zip([
            ["display=shared", "previous_code=17", "observed=18"],
            ["display=shared", "previous_code=18", "observed=17"],
        ]) {
            assert!(
                expected
                    .into_iter()
                    .all(|field| event.split_whitespace().any(|part| part == field)),
                "the change event must identify the display and both raw codes: {event}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn contested_gain_holds_not_owned_until_readback_is_stable() {
        let mut cfg = config();
        cfg.coordination.loss_confirmations = 1;
        cfg.coordination.flap_threshold = 2;
        cfg.coordination.flap_settle = Duration::from_secs(12);
        let sink = Arc::new(ScriptedSink::with_inputs(
            [0x12, 0x11, 0x12, 0x11, 0x11, 0x11, 0x11].map(|code| Ok(Some(code))),
        ));
        let (_cfg, _exec, mut ctl, state, cancel) = setup_with_config(cfg, sink);
        let id = DisplayId("shared".into());
        mark_shared_owned(&state);

        tick().await;
        assert!(matches!(
            ctl.try_recv(),
            Ok(ControlMsg::OwnershipPoll { .. })
        ));
        assert!(matches!(
            ctl.try_recv(),
            Ok(ControlMsg::PublishDaemonEvent(_))
        ));

        for _ in 0..4 {
            tick().await;
            let snapshot = state.snapshot();
            assert!(
                !snapshot[&id].owned,
                "a contested panel must stay not-owned"
            );
            assert!(
                snapshot[&id].contested,
                "raw input changes restart the quiet window"
            );
            assert!(
                ctl.try_recv().is_err(),
                "contested readback must not trigger a wake"
            );
        }

        tick().await;
        let snapshot = state.snapshot();
        assert!(
            !snapshot[&id].contested,
            "the full quiet window ends the hold"
        );
        assert!(
            !snapshot[&id].owned,
            "settling alone does not grant ownership"
        );
        assert!(ctl.try_recv().is_err());

        tick().await;
        assert!(state.snapshot()[&id].owned);
        assert!(matches!(
            ctl.try_recv(),
            Ok(ControlMsg::OwnershipPoll { .. })
        ));
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn contesting_an_owned_panel_reports_loss_to_consumers() {
        let mut cfg = config();
        cfg.coordination.loss_confirmations = 1;
        cfg.coordination.flap_threshold = 3;
        let sink = Arc::new(ScriptedSink::with_inputs(
            [0x12, 0x11, 0x12].map(|code| Ok(Some(code))),
        ));
        let (_cfg, _exec, mut ctl, state, cancel) = setup_with_config(cfg, sink);
        let id = DisplayId("shared".into());
        mark_shared_owned(&state);

        tick().await;
        tick().await;
        assert!(state.snapshot()[&id].owned);
        while ctl.try_recv().is_ok() {}

        tick().await;
        let snapshot = state.snapshot();
        assert!(snapshot[&id].contested);
        assert!(
            !snapshot[&id].owned,
            "the limiter must not freeze ownership"
        );
        assert!(matches!(
            ctl.try_recv(),
            Ok(ControlMsg::OwnershipPoll { display }) if display == id
        ));
        assert!(
            matches!(
                ctl.try_recv(),
                Ok(ControlMsg::PublishDaemonEvent(dormant_core::rules::DaemonEvent::Ownership {
                    display, owned: false, observed_input_code: Some(0x12), ..
                })) if display == id
            ),
            "contested loss must publish not-owned"
        );
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn stray_not_mine_reading_does_not_poke() {
        // Issue #134 anchor: a single not-mine reading must NOT commit a
        // loss and must NOT trigger a control-channel poke, even after two
        // prior owned readings. This is the exact `owned, owned, WRONG`
        // shape from the live journal.
        let sink = Arc::new(ScriptedSink::with_inputs([
            Ok(Some(0x11)),
            Ok(Some(0x11)),
            Ok(Some(0x99)),
            Ok(Some(0x11)),
        ]));
        let (_config_tx, _executors_tx, mut ctl_rx, state, cancel) = setup(sink);
        mark_shared_owned(&state);
        for _ in 0..4 {
            tick().await;
        }
        assert!(
            ctl_rx.try_recv().is_err(),
            "no OwnershipPoll must be sent while verdict stays owned"
        );
        assert!(state.snapshot()[&DisplayId("shared".to_string())].owned);
        cancel.cancel();
    }

    /// An unknown code supplies no ownership evidence.
    #[tokio::test(start_paused = true)]
    async fn unknown_code_treated_as_failure_verdict_held() {
        // peer_read = 0x12 configured; 0x13 is unknown.
        let cfg = config_with_peer_read(0x12);
        let sink = Arc::new(ScriptedSink::with_inputs([
            Ok(Some(0x11)), // tick 1: owned, mine
            Ok(Some(0x13)), // tick 2: unknown, verdict held
            Ok(Some(0x11)), // tick 3: mine again
        ]));
        let (_config_tx, _executors_tx, mut ctl_rx, state, cancel) = setup_with_config(cfg, sink);
        mark_shared_owned(&state);
        let events_layer = EventCapture::default();
        let events = events_layer.0.clone();
        let _guard =
            tracing::subscriber::set_default(tracing_subscriber::registry().with(events_layer));
        for _ in 0..3 {
            tick().await;
        }
        // Verdict must stay owned — the unknown code did not enter the debounce.
        assert!(state.snapshot()[&DisplayId("shared".to_string())].owned);
        assert!(ctl_rx.try_recv().is_err(), "no OwnershipPoll expected");
        let captured = events.lock().unwrap().clone();
        assert_eq!(count_event(&captured, "coord_poll_ok"), 2);
        assert!(
            !captured
                .iter()
                .any(|event| event.starts_with("coord_ownership_loss_deferred ")),
            "unknown code must not trigger loss deferred, got {captured:?}"
        );
        assert!(
            !captured
                .iter()
                .any(|event| event.starts_with("coord_ownership_changed ")),
            "unknown code must not trigger ownership change, got {captured:?}"
        );
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn garbled_reads_hold_verdict_without_reprobe() {
        let cfg = config_with_peer_read(0x12);
        let sink = Arc::new(ScriptedSink::with_inputs(
            std::iter::repeat_with(|| Ok(Some(0x99))).take(12),
        ));
        let (_config_tx, _executors_tx, _ctl_rx, state, cancel) =
            setup_with_config(cfg, sink.clone());
        mark_shared_owned(&state);
        for _ in 0..12 {
            tick().await;
        }

        let record = state.snapshot()[&DisplayId("shared".to_string())].clone();
        assert_eq!(sink.reads(), 12);
        assert_eq!(sink.reprobes(), 0);
        assert!(record.owned);
        assert_eq!(record.consecutive_failures, 0);
        assert!(record.has_unusable_input_since_success());
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn disagreeing_not_mine_reads_hold_verdict_and_emit_disagreement() {
        // Two different known not-mine codes in a row must NOT commit a loss
        // and must surface a disagreement signal — extending the hold-last-verdict
        // path to successful-but-inconsistent reads (issue #134 §3.4 verdict
        // table extension). The disagreeing reading resets the pending counter
        // so the next agreeing reading stays below the 3-confirmation
        // threshold.
        //
        // Configure peer_read = 0x12 so that codes 0x12 and 0x13 can still
        // be distinguished by the debounce: 0x12 is Peer, 0x13 is Unknown
        // (treated as failure by issue #138 Fix B — validation against
        // configured code set).
        let cfg = config_with_peer_read(0x12);
        let sink = Arc::new(ScriptedSink::with_inputs([
            Ok(Some(0x11)), // tick 1: owned, mine
            Ok(Some(0x12)), // tick 2: not-mine peer, pending=1
            Ok(Some(0x13)), // tick 3: Unknown, treated as failure (hold verdict)
            Ok(Some(0x12)), // tick 4: not-mine peer, pending=2 (still under N=3)
        ]));
        let (_config_tx, _executors_tx, mut ctl_rx, state, cancel) = setup_with_config(cfg, sink);
        mark_shared_owned(&state);
        let events_layer = EventCapture::default();
        let events = events_layer.0.clone();
        let _guard =
            tracing::subscriber::set_default(tracing_subscriber::registry().with(events_layer));
        for _ in 0..4 {
            tick().await;
        }
        assert!(ctl_rx.try_recv().is_err(), "no loss commit expected");
        assert!(state.snapshot()[&DisplayId("shared".to_string())].owned);
        // Fix B (#138): Unknown codes (0x13) are treated as transport
        // failures, not as debounce observations — the pending transition
        // from tick 2 (peer code 0x12) survives the failure intact.  Tick 4
        // agrees with it (pending=2), still below confirmations=3.
        // The disagreement at tick 2 (0x11→0x12) fires correctly because
        // both codes are in the configured set.
        let captured = events.lock().unwrap().clone();
        assert!(
            captured
                .iter()
                .any(|event| event.starts_with("coord_poll_disagreement ")),
            "disagreement must fire when 0x11→0x12 (both configured), got {captured:?}"
        );
        // No loss committed — tick 3 was a failure, and tick 4 only brings
        // pending to 2 (under the 3-confirmation threshold).
        assert!(
            !captured
                .iter()
                .any(|event| event.starts_with("coord_ownership_changed ")),
            "no ownership change expected, got {captured:?}"
        );
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn three_agreeing_not_mine_readings_commit_loss_exactly_once() {
        // Issue #134 anchor (positive case): a real sustained input switch
        // (three agreeing not-mine readings) commits exactly one loss.
        // Configure peer_read = 0x12 so 0x12 is a known peer code — unknown
        // codes are treated as transport failures (issue #138 Fix B).
        let cfg = config_with_peer_read(0x12);
        let sink = Arc::new(ScriptedSink::with_inputs([
            Ok(Some(0x12)),
            Ok(Some(0x12)),
            Ok(Some(0x12)),
            Ok(Some(0x12)),
        ]));
        let (_config_tx, _executors_tx, mut ctl_rx, state, cancel) = setup_with_config(cfg, sink);
        mark_shared_owned(&state);
        tick().await;
        tick().await;
        tick().await; // third tick: loss confirmed, OwnershipPoll + PublishDaemonEvent sent
        assert!(matches!(
            ctl_rx.recv().await,
            Some(ControlMsg::OwnershipPoll { .. })
        ));
        assert!(!state.snapshot()[&DisplayId("shared".to_string())].owned);
        // Drain the trailing PublishDaemonEvent before the next tick.
        assert!(matches!(
            ctl_rx.recv().await,
            Some(ControlMsg::PublishDaemonEvent(
                dormant_core::rules::DaemonEvent::Ownership { .. }
            ))
        ));
        tick().await; // fourth tick: already not owned, no further poke
        assert!(ctl_rx.try_recv().is_err());
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn input_lock_holder_pulls_only_after_fresh_input() {
        let mut cfg = config_with_input_lock(0x11);
        cfg.coordination.input_lock_retry = Duration::from_secs(60);
        cfg.displays.get_mut("shared").unwrap().hooks.before_acquire = vec![hook_action("acquire")];
        let sink = Arc::new(ScriptedSink::with_inputs(
            [0x12; 16].map(|code| Ok(Some(code))),
        ));
        let ((_config, _executors, state, cancel), handle, calls) =
            hooked_poller(cfg, Arc::clone(&sink));
        let (activity, rx) = crate::idle_observation::idle_observation_channel();
        handle.set_lock_activity_source(rx);
        mark_shared_owned(&state);
        for _ in 0..2 {
            tick().await;
        }
        sample_input(&activity);
        assert_eq!(
            *sink.writes.lock().unwrap(),
            0,
            "wait for loss confirmation"
        );
        for _ in 0..3 {
            tick().await;
        }
        assert_eq!(
            *sink.writes.lock().unwrap(),
            0,
            "input before the confirmed move must not reclaim the panel"
        );
        sample_input(&activity);
        tick().await;
        assert_eq!(
            *sink.writes.lock().unwrap(),
            1,
            "fresh local input after the confirmed move must pull back to the locked input"
        );
        tick().await;
        assert_eq!(
            *sink.writes.lock().unwrap(),
            1,
            "one input edge must not cause repeated writes"
        );
        for _ in 0..3 {
            tick().await;
        }
        tokio::time::advance(Duration::from_millis(1)).await;
        sample_input(&activity);
        tick().await;
        assert_eq!(
            *sink.writes.lock().unwrap(),
            1,
            "a second confirmed loss with fresh input must honor the retry interval"
        );
        assert_eq!(*calls.lock().unwrap(), ["acquire"]);
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn input_lock_no_pull_when_unlocked_unavailable_or_contested() {
        for case in ["unlocked", "unavailable", "contested"] {
            let mut cfg = if case == "unlocked" {
                config()
            } else {
                config_with_input_lock(0x11)
            };
            cfg.coordination.loss_confirmations = 1;
            let mut inputs = [0x12; 6];
            if case == "contested" {
                cfg.coordination.flap_threshold = 2;
                inputs[1] = 0x11;
            }
            let sink = Arc::new(ScriptedSink::with_inputs(inputs.map(|code| Ok(Some(code)))));
            let ((_cfg, _executors, state, cancel), handle, _hooks) =
                hooked_poller(cfg, sink.clone());
            mark_shared_owned(&state);
            let (activity, rx) = crate::idle_observation::idle_observation_channel();
            handle.set_lock_activity_source(rx);
            for _ in 0..3 {
                tick().await;
            }
            if case == "contested" {
                assert!(state.snapshot()[&DisplayId("shared".into())].contested);
            }
            if case != "unavailable" {
                tokio::time::advance(Duration::from_millis(1)).await;
                sample_input(&activity);
            }
            tick().await;
            assert_eq!(*sink.writes.lock().unwrap(), 0, "must not pull when {case}");
            cancel.cancel();
        }
    }

    fn sample_input(tx: &crate::idle_observation::IdleObservationTx) {
        let now = tokio::time::Instant::now().into_std();
        tx.send_replace(crate::idle_observation::IdleObservation {
            last_activity: Some(now),
            observed_at: now,
            available: true,
        });
    }

    fn config_with_input_lock(code: u8) -> Config {
        let mut value = serde_json::to_value(config()).unwrap();
        value["displays"]["shared"]["input_lock"] = serde_json::json!(code);
        value["displays"]["shared"]["shared_peer_input_write_code"] = serde_json::json!(0x12);
        value["displays"]["shared"]["blank_mode"] = serde_json::json!("brightness_zero");
        serde_json::from_value(value).unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn input_lock_refused_arrival_does_not_blank_without_activity() {
        for available in [false, true] {
            let mut cfg = config_with_input_lock(0x12);
            let hooks = &mut cfg.displays.get_mut("shared").unwrap().hooks;
            hooks.observed_gain_requires_presence = false;
            hooks.on_observed_gain = vec![hook_action("gain")];
            let sink = Arc::new(ScriptedSink::default());
            let ((_cfg, _exec, mut ctl, state, cancel), handle, calls) =
                hooked_poller_with_ctl_rx(cfg, sink);
            let (activity, rx) = crate::idle_observation::idle_observation_channel();
            handle.set_lock_activity_source(rx);
            activity.send_modify(|sample| sample.available = available);
            for _ in 0..3 {
                tick().await;
            }
            assert!(state.snapshot()[&DisplayId("shared".into())].owned);
            for msg in std::iter::from_fn(|| ctl.try_recv().ok()) {
                assert!(
                    !matches!(msg, ControlMsg::InputLockRefuseArrival(_)),
                    "refused arrival must not blank without usable activity"
                );
                assert!(!matches!(
                    msg,
                    ControlMsg::OwnershipPoll { .. } | ControlMsg::InputWake(_)
                ));
            }
            assert!(
                calls.lock().unwrap().is_empty(),
                "refused arrival must not run the gain hook"
            );

            tokio::time::advance(Duration::from_millis(1)).await;
            sample_input(&activity);
            tick().await;
            assert!(
                !std::iter::from_fn(|| ctl.try_recv().ok())
                    .any(|msg| matches!(msg, ControlMsg::InputWake(_))),
                "activity after a refusal without blanking must not request wake"
            );
            cancel.cancel();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn input_lock_non_holder_refuses_unrequested_arrival() {
        let mut cfg = config_with_input_lock(0x12);
        let hooks = &mut cfg.displays.get_mut("shared").unwrap().hooks;
        hooks.observed_gain_requires_presence = false;
        hooks.on_observed_gain = vec![hook_action("gain")];
        hooks.after_acquire = vec![hook_action("acquire")];
        let sink = Arc::new(ScriptedSink::with_inputs(
            [0x11; 3].map(|code| Ok(Some(code))),
        ));
        let ((_config, _executors, mut ctl, _state, cancel), handle, calls) =
            hooked_poller_with_ctl_rx(cfg, Arc::clone(&sink));
        let (activity, rx) = crate::idle_observation::idle_observation_channel();
        handle.set_lock_activity_source(rx);
        sample_input(&activity);
        for _ in 0..3 {
            tick().await;
        }
        assert!(
            calls.lock().unwrap().is_empty(),
            "unrequested arrival must not run the observed gain hook"
        );
        let messages: Vec<_> = std::iter::from_fn(|| ctl.try_recv().ok()).collect();
        assert!(
            messages
                .iter()
                .any(|msg| matches!(msg, ControlMsg::InputLockRefuseArrival(_))),
            "unrequested arrival must dispatch soft blank"
        );
        assert!(
            !messages.iter().any(|msg| matches!(
                msg,
                ControlMsg::OwnershipPoll { .. } | ControlMsg::InputWake(_)
            )),
            "unrequested arrival must not request wake"
        );

        tokio::time::advance(Duration::from_millis(1)).await;
        sample_input(&activity);
        tick().await;
        assert!(
            std::iter::from_fn(|| ctl.try_recv().ok())
                .any(|msg| matches!(msg, ControlMsg::InputWake(_))),
            "real local input after refusal must dispatch a normal wake"
        );

        assert_eq!(
            handle
                .pull(DisplayId("shared".into()), SwitchReason::Cli, true)
                .await,
            SwitchOutcome::Switched
        );
        assert_eq!(*calls.lock().unwrap(), ["acquire"]);
        assert!(
            std::iter::from_fn(|| ctl.try_recv().ok())
                .any(|msg| matches!(msg, ControlMsg::InputWake(_)))
        );
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn input_lock_refuses_push_away_but_allows_switch_to_lock() {
        let display = DisplayId("shared".into());
        let sink = Arc::new(ScriptedSink::default());
        let ((cfg_tx, _exec, _state, cancel), handle, _calls) =
            hooked_poller(config_with_input_lock(0x11), Arc::clone(&sink));
        let result = handle.push(display.clone(), SwitchReason::Cli, true).await;
        assert_eq!(
            *sink.writes.lock().unwrap(),
            0,
            "locked push to the non-holder must not write: {result:?}"
        );
        assert!(format!("{result:?}").contains("locked to input 17"));
        cfg_tx.send_replace(Arc::new(config_with_input_lock(0x12)));
        assert_eq!(
            handle.push(display, SwitchReason::Cli, true).await,
            SwitchOutcome::Switched
        );
        assert_eq!(*sink.writes.lock().unwrap(), 1);
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn committed_gain_fires_observed_gain_hook() {
        let capture = EventCapture::default();
        let events = capture.0.clone();
        let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(capture));
        let mut cfg = config();
        cfg.displays
            .get_mut("shared")
            .unwrap()
            .hooks
            .on_observed_gain = vec![hook_action("gain")];
        cfg.displays
            .get_mut("shared")
            .unwrap()
            .hooks
            .on_observed_loss = vec![hook_action("loss")];
        let sink = Arc::new(ScriptedSink::with_inputs([
            Ok(Some(0x12)),
            Ok(Some(0x12)),
            Ok(Some(0x12)),
            Ok(Some(0x11)),
            Ok(Some(0x11)),
            Ok(Some(0x11)),
        ]));
        let ((_config_tx, _executors_tx, state, cancel), _handle, calls) = hooked_poller(cfg, sink);
        mark_shared_owned(&state);
        for _ in 0..6 {
            tick().await;
        }
        assert!(state.snapshot()[&DisplayId("shared".into())].owned);
        assert_eq!(*calls.lock().unwrap(), ["loss", "gain"]);
        let events = events.lock().unwrap();
        let deferred: Vec<_> = events
            .iter()
            .filter_map(|event| event.strip_prefix("coord_ownership_gain_deferred "))
            .collect();
        assert_eq!(deferred.len(), 2, "both pending gain reads must log");
        assert!(
            deferred[0].contains("pending_count=1") && deferred[1].contains("pending_count=2"),
            "each deferred gain event must report its confirmation count: {deferred:?}"
        );
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn observed_gain_publishes_usb_target_without_input_wake() {
        let mut cfg = config();
        let hooks = &mut cfg.displays.get_mut("shared").unwrap().hooks;
        hooks.observed_gain_requires_presence = false;
        hooks.on_observed_gain = vec![dormant_core::config::HookAction {
            command: None,
            mqtt: Some(dormant_core::config::schema::HookMqtt {
                topic: "dormant/kvm/usb-target".into(),
                payload: "mac".into(),
            }),
            ..hook_action("unused")
        }];
        let sink = Arc::new(ScriptedSink {
            command_input: Some(0x11),
            ..ScriptedSink::with_inputs([
                Ok(Some(0x12)),
                Ok(Some(0x12)),
                Ok(Some(0x12)),
                Ok(Some(0x11)),
                Ok(Some(0x11)),
                Ok(Some(0x11)),
            ])
        });
        let ((_config_tx, _executors_tx, mut ctl_rx, state, cancel), handle, calls) =
            hooked_poller_with_ctl_rx(cfg, Arc::clone(&sink));
        let display = DisplayId("shared".into());
        for _ in 0..3 {
            tick().await;
        }
        assert!(!state.snapshot()[&display].owned);
        for _ in 0..3 {
            tick().await;
        }
        assert!(state.snapshot()[&display].owned);
        assert_eq!(*calls.lock().unwrap(), ["dormant/kvm/usb-target=mac"]);
        assert_eq!(*sink.writes.lock().unwrap(), 0);
        while let Ok(msg) = ctl_rx.try_recv() {
            assert!(
                !matches!(msg, ControlMsg::InputWake(_)),
                "observed gain must not send InputWake"
            );
        }

        assert_eq!(
            handle.pull(display.clone(), SwitchReason::Cli, false).await,
            SwitchOutcome::AlreadyLocal
        );
        assert!(
            matches!(ctl_rx.try_recv(), Ok(ControlMsg::InputWake(id)) if id == display),
            "operator pull after an observed gain must send InputWake"
        );
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn observed_return_fires_observed_gain_hook() {
        let capture = EventCapture::default();
        let events = capture.0.clone();
        let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(capture));
        let mut cfg = config();
        cfg.displays
            .get_mut("shared")
            .unwrap()
            .hooks
            .on_observed_gain = vec![hook_action("gain")];
        cfg.displays
            .get_mut("shared")
            .unwrap()
            .hooks
            .on_observed_loss = vec![hook_action("loss")];
        let sink = Arc::new(ScriptedSink::with_inputs([
            Ok(Some(0x12)),
            Ok(Some(0x11)),
            Ok(Some(0x11)),
            Ok(Some(0x11)),
            Ok(Some(0x11)),
        ]));
        let ((_config_tx, _executors_tx, mut ctl_rx, state, cancel), _handle, calls) =
            hooked_poller_with_ctl_rx(cfg, sink);
        mark_shared_owned(&state);
        for _ in 0..5 {
            tick().await;
        }
        assert!(state.snapshot()[&DisplayId("shared".into())].owned);
        // A return is not an ownership transition: the only control traffic
        // allowed is the presence query that gates the hook.
        while let Ok(msg) = ctl_rx.try_recv() {
            assert!(
                matches!(msg, ControlMsg::QueryPresenceConfirmed { .. }),
                "no ownership transition should be published"
            );
        }
        assert_eq!(*calls.lock().unwrap(), ["gain"]);
        assert_eq!(
            count_event(&events.lock().unwrap(), "coord_ownership_returned"),
            1,
            "a confirmed return must log once even without an ownership transition"
        );
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn committed_loss_fires_only_observed_loss_hook() {
        let mut cfg = config();
        cfg.displays
            .get_mut("shared")
            .unwrap()
            .hooks
            .on_observed_gain = vec![hook_action("gain")];
        cfg.displays
            .get_mut("shared")
            .unwrap()
            .hooks
            .on_observed_loss = vec![hook_action("loss")];
        let sink = Arc::new(ScriptedSink::with_inputs([
            Ok(Some(0x12)),
            Ok(Some(0x12)),
            Ok(Some(0x12)),
        ]));
        let ((_config_tx, _executors_tx, state, cancel), _handle, calls) = hooked_poller(cfg, sink);
        mark_shared_owned(&state);
        for _ in 0..3 {
            tick().await;
        }
        assert!(!state.snapshot()[&DisplayId("shared".into())].owned);
        assert_eq!(*calls.lock().unwrap(), ["loss"]);
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn pull_does_not_fire_observed_gain_hook() {
        let mut cfg = config();
        cfg.displays
            .get_mut("shared")
            .unwrap()
            .hooks
            .on_observed_gain = vec![hook_action("gain")];
        let sink = Arc::new(ScriptedSink::with_inputs([
            Ok(Some(0x12)),
            Ok(Some(0x12)),
            Ok(Some(0x12)),
            Ok(Some(0x11)),
            Ok(Some(0x11)),
            Ok(Some(0x11)),
        ]));
        let ((_config_tx, _executors_tx, state, cancel), handle, calls) =
            hooked_poller(cfg, Arc::clone(&sink));
        for _ in 0..3 {
            tick().await;
        }
        assert!(!state.snapshot()[&DisplayId("shared".into())].owned);
        assert_eq!(
            handle
                .pull(DisplayId("shared".into()), SwitchReason::Cli, false)
                .await,
            SwitchOutcome::Switched
        );
        assert_eq!(*sink.writes.lock().unwrap(), 1);
        for _ in 0..3 {
            tick().await;
        }
        assert!(state.snapshot()[&DisplayId("shared".into())].owned);
        assert!(
            calls.lock().unwrap().is_empty(),
            "initiated pull must not fire observed gain"
        );
        cancel.cancel();
    }

    /// Drain every pending `ControlMsg` and answer each
    /// `QueryPresenceConfirmed` from `script`, falling back to `Some(false)`
    /// (the conservative "stay deferred" answer) once the script is exhausted
    /// so a runaway tick cannot fire a hook the test is not prepared for.
    /// Other variants (`OwnershipPoll`, `PublishDaemonEvent`) are dropped.
    /// Yields afterwards so the poller, parked on the oneshot reply, resumes
    /// before the next tick advances paused time past the 1-second
    /// presence-query timeout.
    async fn answer_presence_scripted(
        ctl_rx: &mut mpsc::Receiver<ControlMsg>,
        script: &mut VecDeque<Option<bool>>,
    ) {
        while let Ok(msg) = ctl_rx.try_recv() {
            if let ControlMsg::QueryPresenceConfirmed { reply, .. } = msg {
                let answer = script.pop_front().unwrap_or(Some(false));
                let _ = reply.send(answer);
            }
        }
        tokio::task::yield_now().await;
    }

    #[tokio::test(start_paused = true)]
    async fn presence_query_distinguishes_no_rule_from_a_missing_reply() {
        let display = DisplayId("shared".into());

        // The engine answers `None`: no rule drives the display. That is an
        // answer, and must not be reported as a failed query.
        let (tx, mut rx) = mpsc::channel(1);
        let answerer = tokio::spawn(async move {
            if let Some(ControlMsg::QueryPresenceConfirmed { reply, .. }) = rx.recv().await {
                let _ = reply.send(None);
            }
        });
        assert_eq!(
            super::query_presence_confirmed(&tx, &display).await,
            Ok(None)
        );
        answerer.await.unwrap();

        // The engine drops the reply (a reload discarded the query).
        let (tx, mut rx) = mpsc::channel(1);
        let dropper = tokio::spawn(async move {
            let _ = rx.recv().await;
        });
        assert_eq!(
            super::query_presence_confirmed(&tx, &display).await,
            Err(super::PresenceQueryFailed)
        );
        dropper.await.unwrap();

        // Nobody answers before the bounded timeout.
        let (tx, _rx) = mpsc::channel(1);
        assert_eq!(
            super::query_presence_confirmed(&tx, &display).await,
            Err(super::PresenceQueryFailed)
        );
    }

    /// Add the standard `on_observed_gain`/`on_observed_loss` hook
    /// configuration that the gating tests share.
    fn cfg_with_gain_loss_hooks(cfg: &mut Config) {
        let display = cfg.displays.get_mut("shared").unwrap();
        display.hooks.on_observed_gain = vec![hook_action("gain")];
        display.hooks.on_observed_loss = vec![hook_action("loss")];
    }

    #[tokio::test(start_paused = true)]
    async fn deferred_observed_gain_releases_when_presence_confirmed() {
        let mut cfg = config();
        cfg_with_gain_loss_hooks(&mut cfg);
        // loss_confirmations = 3 (default), poll_interval = 6 s.
        // tick 1-3: 0x12 → loss commits at tick 3 → "loss" hook fires
        // tick 4-6: 0x11 → gain commits at tick 6 → gate → Some(false)
        //   → defer, mark pending, log observed_gain_deferred
        // tick 7:    no transition → drain pending → query → Some(true)
        //   → fire "gain" hook once, clear pending, log observed_gain_released
        // tick 8-9:  pending empty → no further fire
        let sink = Arc::new(ScriptedSink::with_inputs([
            Ok(Some(0x12)),
            Ok(Some(0x12)),
            Ok(Some(0x12)),
            Ok(Some(0x11)),
            Ok(Some(0x11)),
            Ok(Some(0x11)),
            Ok(Some(0x11)),
            Ok(Some(0x11)),
            Ok(Some(0x11)),
        ]));
        let ((_config_tx, _executors_tx, mut ctl_rx, state, cancel), _handle, calls) =
            hooked_poller_with_ctl_rx(cfg, sink);
        mark_shared_owned(&state);
        let mut script = VecDeque::from([
            // tick 6 — gate query after committed gain
            Some(false),
            // tick 7 — pending-tick query: presence confirmed → release
            Some(true),
        ]);
        for tick_n in 1..=9 {
            tick().await;
            answer_presence_scripted(&mut ctl_rx, &mut script).await;
            if tick_n == 6 {
                let recorded = calls.lock().unwrap().clone();
                assert_eq!(
                    recorded,
                    vec!["loss".to_string()],
                    "the gain hook must defer while presence is unconfirmed (tick 6)"
                );
            }
            if tick_n == 7 {
                let recorded = calls.lock().unwrap().clone();
                assert_eq!(
                    recorded,
                    vec!["loss".to_string(), "gain".to_string()],
                    "the deferred gain hook must fire once presence is confirmed (tick 7)"
                );
            }
        }
        assert!(state.snapshot()[&DisplayId("shared".into())].owned);
        let recorded = calls.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec!["loss".to_string(), "gain".to_string()],
            "gain must fire exactly once after the deferred release"
        );
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn committed_loss_clears_pending_observed_gain() {
        let mut cfg = config();
        cfg_with_gain_loss_hooks(&mut cfg);
        // tick 1-3: 0x12 → loss commits → "loss" hook fires
        // tick 4-6: 0x11 → gain commits → gate → Some(false) → defer
        // tick 7-9: 0x12 → loss commits → CLEAR pending, "loss" hook fires
        // tick 10-12: 0x12 → no transitions; pending empty; no further fire
        // The deferred gain never fires: the committed loss cleared it.
        let sink = Arc::new(ScriptedSink::with_inputs([
            Ok(Some(0x12)),
            Ok(Some(0x12)),
            Ok(Some(0x12)),
            Ok(Some(0x11)),
            Ok(Some(0x11)),
            Ok(Some(0x11)),
            Ok(Some(0x12)),
            Ok(Some(0x12)),
            Ok(Some(0x12)),
            Ok(Some(0x12)),
            Ok(Some(0x12)),
            Ok(Some(0x12)),
        ]));
        let ((_config_tx, _executors_tx, mut ctl_rx, state, cancel), _handle, calls) =
            hooked_poller_with_ctl_rx(cfg, sink);
        mark_shared_owned(&state);
        // Nobody is present while the display is owned (ticks 1-9). Presence
        // is confirmed from tick 10, after the loss has committed: a deferral
        // that survived the loss would fire the gain hook then.
        for tick_no in 1..=12 {
            tick().await;
            let answer = Some(tick_no >= 10);
            while let Ok(msg) = ctl_rx.try_recv() {
                if let ControlMsg::QueryPresenceConfirmed { reply, .. } = msg {
                    let _ = reply.send(answer);
                }
            }
            tokio::task::yield_now().await;
        }
        assert!(!state.snapshot()[&DisplayId("shared".into())].owned);
        let recorded = calls.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec!["loss".to_string(), "loss".to_string()],
            "no observed_gain hook must fire after the pending was cleared"
        );
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn committed_gain_with_presence_true_fires_immediately() {
        let mut cfg = config();
        cfg_with_gain_loss_hooks(&mut cfg);
        let sink = Arc::new(ScriptedSink::with_inputs([
            Ok(Some(0x12)),
            Ok(Some(0x12)),
            Ok(Some(0x12)),
            Ok(Some(0x11)),
            Ok(Some(0x11)),
            Ok(Some(0x11)),
        ]));
        let ((_config_tx, _executors_tx, mut ctl_rx, state, cancel), _handle, calls) =
            hooked_poller_with_ctl_rx(cfg, sink);
        mark_shared_owned(&state);
        let mut script = VecDeque::from([Some(true)]);
        for _ in 0..6 {
            tick().await;
            answer_presence_scripted(&mut ctl_rx, &mut script).await;
        }
        assert!(state.snapshot()[&DisplayId("shared".into())].owned);
        assert_eq!(*calls.lock().unwrap(), ["loss", "gain"]);
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn observed_return_with_presence_false_deferred_then_released() {
        let mut cfg = config();
        cfg_with_gain_loss_hooks(&mut cfg);
        // tick 1: 0x12 → peer sighting (owned stays true; too brief to commit)
        // tick 2: 0x11 → observed_return = true → gate → Some(false) → defer
        // tick 3: pending → query → Some(true) → fire "gain" hook, clear pending
        // tick 4-5: pending empty, no fire
        let sink = Arc::new(ScriptedSink::with_inputs([
            Ok(Some(0x12)),
            Ok(Some(0x11)),
            Ok(Some(0x11)),
            Ok(Some(0x11)),
            Ok(Some(0x11)),
        ]));
        let ((_config_tx, _executors_tx, mut ctl_rx, state, cancel), _handle, calls) =
            hooked_poller_with_ctl_rx(cfg, sink);
        mark_shared_owned(&state);
        let mut script = VecDeque::from([Some(false), Some(true)]);
        for tick_n in 1..=5 {
            tick().await;
            answer_presence_scripted(&mut ctl_rx, &mut script).await;
            if tick_n == 4 {
                let recorded = calls.lock().unwrap().clone();
                assert_eq!(
                    recorded,
                    Vec::<String>::new(),
                    "the observed_return hook must defer while presence is unconfirmed (tick 4)"
                );
            }
            if tick_n == 5 {
                let recorded = calls.lock().unwrap().clone();
                assert_eq!(
                    recorded,
                    vec!["gain".to_string()],
                    "the deferred observed_return hook must fire once presence is confirmed (tick 5)"
                );
            }
        }
        assert!(state.snapshot()[&DisplayId("shared".into())].owned);
        let recorded = calls.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec!["gain".to_string()],
            "observed_return deferred then released fires exactly once"
        );
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn knob_disabled_skips_presence_query() {
        let mut cfg = config();
        cfg_with_gain_loss_hooks(&mut cfg);
        // The display opts out of the presence gate.
        cfg.displays
            .get_mut("shared")
            .unwrap()
            .hooks
            .observed_gain_requires_presence = false;
        let sink = Arc::new(ScriptedSink::with_inputs([
            Ok(Some(0x12)),
            Ok(Some(0x12)),
            Ok(Some(0x12)),
            Ok(Some(0x11)),
            Ok(Some(0x11)),
            Ok(Some(0x11)),
        ]));
        let ((_config_tx, _executors_tx, mut ctl_rx, state, cancel), _handle, calls) =
            hooked_poller_with_ctl_rx(cfg, sink);
        mark_shared_owned(&state);
        for _ in 0..6 {
            tick().await;
        }
        // The poller must never have sent a presence query when the knob
        // is off — every message on ctl_rx is `OwnershipPoll`,
        // `PublishDaemonEvent`, or some other variant, but NOT
        // `QueryPresenceConfirmed`.
        while let Ok(msg) = ctl_rx.try_recv() {
            assert!(
                !matches!(msg, ControlMsg::QueryPresenceConfirmed { .. }),
                "knob=false must not query presence, got {msg:?}"
            );
        }
        assert_eq!(*calls.lock().unwrap(), ["loss", "gain"]);
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn dropped_query_reply_fails_open_and_fires_hook() {
        let mut cfg = config();
        cfg_with_gain_loss_hooks(&mut cfg);
        let sink = Arc::new(ScriptedSink::with_inputs([
            Ok(Some(0x12)),
            Ok(Some(0x12)),
            Ok(Some(0x12)),
            Ok(Some(0x11)),
            Ok(Some(0x11)),
            Ok(Some(0x11)),
            Ok(Some(0x11)),
        ]));
        let ((_config_tx, _executors_tx, mut ctl_rx, state, cancel), _handle, calls) =
            hooked_poller_with_ctl_rx(cfg, sink);
        mark_shared_owned(&state);
        for _ in 0..7 {
            tick().await;
            // Drop every presence query's reply so the poller's
            // `reply_rx` returns `Err` and the gate fails open.
            while let Ok(msg) = ctl_rx.try_recv() {
                if let ControlMsg::QueryPresenceConfirmed { reply, .. } = msg {
                    drop(reply);
                }
            }
            // Give the wakened poller task a chance to consume the
            // dropped sender's wakeup before the next tick's advance
            // trips the 1-second presence-query timeout fail-open path.
            tokio::task::yield_now().await;
        }
        assert_eq!(
            *calls.lock().unwrap(),
            ["loss", "gain"],
            "dropped reply must fail open and fire the gain hook"
        );
        cancel.cancel();
    }
}
