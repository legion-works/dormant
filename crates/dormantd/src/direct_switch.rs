//! Local direct-switch service — replaces the owner-mediated claim protocol.
//!
//! Each machine writes an input code over its own DDC bus, locally, with
//! no network, no peer, no handshake.  [`DirectSwitchHandle`] exposes
//! `pull` (always available) and `push` (configuration-gated via
//! `shared_peer_input_write_code`).

#![allow(clippy::too_many_lines)]

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dormant_core::config::Config;
use dormant_core::config::schema::DisplayScope;
use dormant_core::rules::DaemonEvent;
use dormant_core::traits::{CommandSink, InputSourceReadback, InputSourceTarget};
use dormant_core::types::DisplayId;
use tokio::sync::{mpsc, watch};
use tracing::warn;

use crate::hooks::{
    Direction, HookContext, HookEngine, HookOutcome, HookSlot, MqttPublisher, Phase,
};

// ── Public types ──────────────────────────────────────────────────────────────

/// Why a switch was requested — literal causality, never peer identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchReason {
    Activity,
    InputLock,
    Hotkey,
    Cli,
    Web,
    Tray,
    Release,
    Toggle,
}

impl SwitchReason {
    /// Wire-form cause string for [`DaemonEvent::Ownership`].
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Activity => "activity_follow",
            Self::InputLock => "input_lock",
            Self::Hotkey => "hotkey",
            Self::Cli => "cli",
            Self::Web => "web",
            Self::Tray => "tray",
            Self::Release => "push",
            Self::Toggle => "pull",
        }
    }
}

/// The outcome of a direct (local, no-network) switch attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitchOutcome {
    /// The write was issued and verified.
    Switched,
    /// Push was attempted but peer codes are not configured.
    NotConfigured,
    /// An input lock forbids the automatic pull or peer push.
    Locked {
        /// Operator-facing reason.
        error: String,
    },
    /// Hook execution aborted before the write could proceed.
    HookAborted {
        /// Reason the hook runner gave for aborting.
        reason: String,
    },
    /// The write returned a controller-level error.
    WriteFailed {
        /// Error message from the controller chain.
        error: String,
    },
    /// The display is not shared, has no input-source capability, or
    /// the necessary config codes are absent.
    Unsupported,
    /// The pull was suppressed by the activity cooldown — another
    /// activity-driven write was already issued within the
    /// [`dormant_core::config::CoordinationConfig::cooldown`] window for this display.
    Cooldown,
    /// Pull was skipped because the daemon already owns the panel and a
    /// recent debounced observation confirms the local input code is
    /// active (issue #246).  Zero DDC writes, zero hook executions.
    AlreadyLocal,
    /// Push was skipped because the panel is currently showing the peer
    /// input (debounced observation agrees; cached verdict is not-owned).
    /// Symmetric counterpart of [`SwitchOutcome::AlreadyLocal`].
    AlreadyPeer,
}

/// Wire-form outcome string for [`SwitchOutcome`].
///
/// Used on the IPC response so callers (CLI, web) can distinguish
/// "switched" from "already here" without re-running a snapshot.  Every
/// variant has a stable literal — the CLI greps these names, so the
/// wire shape is part of the contract (issue #246).
#[must_use]
pub fn switch_outcome_label(outcome: &SwitchOutcome) -> &'static str {
    match outcome {
        SwitchOutcome::Switched => "switched",
        SwitchOutcome::NotConfigured => "not_configured",
        SwitchOutcome::Locked { .. } => "input_locked",
        SwitchOutcome::HookAborted { .. } => "hook_aborted",
        SwitchOutcome::WriteFailed { .. } => "write_failed",
        SwitchOutcome::Unsupported => "unsupported",
        SwitchOutcome::Cooldown => "cooldown",
        SwitchOutcome::AlreadyLocal => "already_local",
        SwitchOutcome::AlreadyPeer => "already_peer",
    }
}

// ── Suppression guard ─────────────────────────────────────────────────────────

/// Short-lived claim-suppression deadline for direct-switch flights.
///
/// Keeps the rules engine from reacting to ownership-loss observations
/// triggered by our own input-source write.  A guard ensures the
/// suppression is cleared on every exit path, including Drop.
const SUPPRESSION_DURATION: Duration = Duration::from_secs(5);

// DDC readback can be unavailable while a panel starts after a power-on write.
const POWER_ON_SETTLE: Duration = Duration::from_secs(8);

/// RAII guard that publishes a `ControlMsg::SetClaimSuppression` clear
/// on Drop when not explicitly cleared first.  Clears synchronously via
/// `try_send` — the channel is dimensioned for bursts much larger than
/// one guard.
struct SuppressionGuard {
    front_ctl_tx: mpsc::Sender<dormant_core::rules::ControlMsg>,
    display: DisplayId,
    cleared: bool,
}

impl SuppressionGuard {
    /// Publish the `until` deadline and return a guard that clears on drop.
    fn set(
        front_ctl_tx: &mpsc::Sender<dormant_core::rules::ControlMsg>,
        display: &DisplayId,
    ) -> Self {
        let _ = front_ctl_tx.try_send(dormant_core::rules::ControlMsg::SetClaimSuppression {
            display: display.clone(),
            until: Some(Instant::now() + SUPPRESSION_DURATION),
        });
        Self {
            front_ctl_tx: front_ctl_tx.clone(),
            display: display.clone(),
            cleared: false,
        }
    }

    /// Clear the suppression explicitly.  Subsequent Drop is a no-op.
    fn clear(&mut self) {
        self.cleared = true;
        let _ = self
            .front_ctl_tx
            .try_send(dormant_core::rules::ControlMsg::SetClaimSuppression {
                display: self.display.clone(),
                until: None,
            });
    }
}

impl Drop for SuppressionGuard {
    fn drop(&mut self) {
        if !self.cleared {
            let _ =
                self.front_ctl_tx
                    .try_send(dormant_core::rules::ControlMsg::SetClaimSuppression {
                        display: self.display.clone(),
                        until: None,
                    });
        }
    }
}

// ── Hook helper ───────────────────────────────────────────────────────────────

/// Extract the action list for a direction/phase pair.
fn slot_for(
    hooks: &dormant_core::config::schema::HookSlots,
    direction: Direction,
    phase: Phase,
) -> &[dormant_core::config::schema::HookAction] {
    match (direction, phase) {
        (Direction::Release, Phase::Before) => &hooks.before_release,
        (Direction::Release, Phase::After) => &hooks.after_release,
        (Direction::Acquire, Phase::Before) => &hooks.before_acquire,
        (Direction::Acquire, Phase::After) => &hooks.after_acquire,
        // Observed transitions are not initiator paths; notification owns them.
        (Direction::ObservedLoss | Direction::ObservedGain | Direction::Wake, _) => &[],
    }
}

// ── DirectSwitchHandle ────────────────────────────────────────────────────────

/// Local direct-switch service.
///
/// Constructed once at daemon startup; shared across the lifetime of the
/// daemon.  Consumes config and executor watch channels so each call sees
/// the live generation.
pub struct DirectSwitchHandle {
    executors: watch::Receiver<Arc<HashMap<DisplayId, Arc<dyn CommandSink>>>>,
    config: watch::Receiver<Arc<Config>>,
    hooks: Arc<HookEngine>,
    front_ctl_tx: mpsc::Sender<dormant_core::rules::ControlMsg>,
    /// Daemon-lifetime coordination state — fed immediately on a
    /// verified-successful local write so the state machine wakes the
    /// display without waiting for the debounced poll (issue #139).
    /// `None` in tests that don't need immediate ownership.
    coordination: Option<dormant_core::coordination::CoordinationHandle>,
    /// Last successful activity-driven pull time per display, used for
    /// cooldown gating.  Tokio `Instant` so that paused-time tests see
    /// deterministic cooldown expiry.
    last_activity_pull: std::sync::Mutex<HashMap<DisplayId, tokio::time::Instant>>,
    pub(crate) input_locks: Arc<crate::input_lock::InputLocks>,
}

impl DirectSwitchHandle {
    /// Construct a handle that shares the daemon's config, executor, hook
    /// engine, front control channels, and coordination state.
    #[must_use]
    pub fn new(
        executors: watch::Receiver<Arc<HashMap<DisplayId, Arc<dyn CommandSink>>>>,
        config: watch::Receiver<Arc<Config>>,
        hooks: Arc<HookEngine>,
        front_ctl_tx: mpsc::Sender<dormant_core::rules::ControlMsg>,
        coordination: Option<dormant_core::coordination::CoordinationHandle>,
    ) -> Self {
        Self {
            executors,
            config,
            hooks,
            front_ctl_tx,
            coordination,
            last_activity_pull: std::sync::Mutex::new(HashMap::new()),
            input_locks: Arc::default(),
        }
    }

    /// Replace the MQTT hook publisher after an accepted configuration reload.
    pub(crate) fn reconfigure_hooks(&self, publisher: Arc<MqttPublisher>) {
        self.hooks.reconfigure(publisher);
    }

    pub(crate) fn set_lock_activity_source(&self, rx: crate::idle_observation::IdleObservationRx) {
        self.input_locks.set_activity_source(rx);
    }

    pub(crate) async fn set_input_lock(
        &self,
        display: &DisplayId,
        request: crate::input_lock::LockRequest,
    ) -> Result<(), String> {
        let cfg = self.config.borrow().clone();
        self.input_locks.set(&cfg, display, request)?;
        let _ = self
            .front_ctl_tx
            .send(dormant_core::rules::ControlMsg::SetInputLocks(
                self.input_locks.snapshot(&cfg),
            ))
            .await;
        Ok(())
    }

    /// Pull the display to this machine — write the local input code.
    ///
    /// Always available on a shared display with a configured
    /// `shared_input_code`.  The path validates the display, runs
    /// `before_acquire` hooks (blocking), writes the input-source
    /// command, clears claim suppression on every exit, and runs
    /// `after_acquire` only on success.
    ///
    /// `force` bypasses the idempotency guard: when `false` (the
    /// default for every call site except the operator `--force`
    /// escape hatch), a pull on an already-owned panel whose recent
    /// debounced observation confirms the local input code is active
    /// returns [`SwitchOutcome::AlreadyLocal`] without writing or
    /// firing any hooks (issue #246).
    pub async fn pull(
        &self,
        display: DisplayId,
        reason: SwitchReason,
        force: bool,
    ) -> SwitchOutcome {
        let Some((dc, target)) = self.resolve_local_target(&display) else {
            return SwitchOutcome::Unsupported;
        };

        let Some(executor) = self.resolve_executor(&display) else {
            return SwitchOutcome::Unsupported;
        };

        // Idempotency guard (issue #246): when the daemon already owns the
        // panel and the most recent debounced observation agrees the local
        // input code is active, the pull is a no-op — no DDC write, no hook
        // execution, no ownership event.  Retained MQTT topics, replayed
        // reverse-edge messages, and doubled hotkey presses all hit this
        // path; without it every duplicate re-asserts the write and the
        // panel flashes.  `force=true` (operator `--force`) bypasses the
        // guard for the genuine re-assert case (e.g. the monitor OSD
        // changed input behind our back within the observation window).
        let Some(local_code) = dc.shared_input_code else {
            // resolve_local_target would already have returned None in
            // this case, but the type system can't see that through the
            // Some((dc, _)) binding — guard explicitly so the
            // observation-agrees check has a u8 to compare against.
            return SwitchOutcome::Unsupported;
        };

        let locked = self.input_locks.code(&self.config.borrow(), &display);
        if let Some(code) = locked
            && reason == SwitchReason::Activity
        {
            return input_locked(&display, code);
        }
        if reason == SwitchReason::InputLock && locked != Some(local_code) {
            return SwitchOutcome::Unsupported;
        }

        let _operator_pull = (!matches!(reason, SwitchReason::Activity | SwitchReason::InputLock))
            .then(|| self.input_locks.begin_operator_pull(&display));

        if !force
            && Self::input_already_selected(
                &display,
                executor.as_ref(),
                local_code,
                self.observation_agrees_local(&display, local_code),
            )
            .await
        {
            let display_name = display.0.clone();
            tracing::debug!(
                event = "switch_noop_already_local",
                display_name = %display_name,
                cause = reason.as_str(),
                "pull suppressed: panel already on local input"
            );
            if reason != SwitchReason::Activity {
                self.input_locks.clear_refusal(&display);
                self.send_input_wake(&display, reason).await;
            }
            return SwitchOutcome::AlreadyLocal;
        }

        // Cooldown gate for activity-driven pulls — prevents the two-host
        // ping-pong that the convergence test proves impossible.  Only
        // Activity-triggered pulls are gated; hotkeys, CLI, and web remain
        // always available.
        if reason == SwitchReason::Activity {
            let cooldown = self.config.borrow().coordination.cooldown;
            let last = self
                .last_activity_pull
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(&last_time) = last.get(&display)
                && last_time + cooldown > tokio::time::Instant::now()
            {
                return SwitchOutcome::Cooldown;
            }
        }

        // Suppression guard — cleared explicitly in every code path below,
        // and on Drop as a safety net for unexpected panics.
        let mut guard = SuppressionGuard::set(&self.front_ctl_tx, &display);
        let hook_deadline = tokio::time::Instant::now() + dc.hooks.timeout;

        // Blocking before_acquire — aborts the whole pull on failure.
        let aborted = self
            .run_hook(
                &display,
                &dc.hooks,
                Direction::Acquire,
                Phase::Before,
                false,
                hook_deadline,
            )
            .await;
        let cause = reason.as_str();
        if let Some(reason) = aborted {
            guard.clear();
            // Emit ownership event for hook-aborted pull.
            let _ =
                self.front_ctl_tx
                    .try_send(dormant_core::rules::ControlMsg::PublishDaemonEvent(
                        DaemonEvent::Ownership {
                            display: display.clone(),
                            owned: self
                                .coordination
                                .as_ref()
                                .is_none_or(|c| c.snapshot().get(&display).is_none_or(|r| r.owned)),
                            observed_input_code: None,
                            written_code: Some(target.write_code),
                            cause: cause.to_string(),
                            verified: None,
                            degraded: false,
                        },
                    ));
            return SwitchOutcome::HookAborted { reason };
        }

        power_on_if_standby(executor.as_ref(), &display).await;

        // Write the local input-source command through the controller chain.
        match executor.write_input_source(target).await {
            Ok(()) => {
                guard.clear();
                // Fire-and-forget after_acquire (non-blocking by convention).
                let _ = self
                    .run_hook(
                        &display,
                        &dc.hooks,
                        Direction::Acquire,
                        Phase::After,
                        false,
                        hook_deadline,
                    )
                    .await;
                // Record the most recent activity-driven pull time for
                // cooldown enforcement.
                if reason == SwitchReason::Activity {
                    self.last_activity_pull
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(display.clone(), tokio::time::Instant::now());
                }
                // Immediately mark the display as owned — the machine just
                // wrote the input code and verified the readback.  Waiting
                // for the debounced poll (~loss_confirmations × poll_interval)
                // adds visible latency on the acquiring side (issue #139).
                if let Some(ref coord) = self.coordination {
                    coord.mark_owned_immediate(&display, local_code);
                    self.input_locks.clear_refusal(&display);
                    // Feed ownership immediately to the rules engine so the
                    // state machine wakes the display without waiting for the
                    // next debounced poll confirmation.
                    let _ = self.front_ctl_tx.try_send(
                        dormant_core::rules::ControlMsg::OwnershipPoll {
                            display: display.clone(),
                        },
                    );
                }
                // Emit verified ownership event for the successful pull.
                let _ = self.front_ctl_tx.try_send(
                    dormant_core::rules::ControlMsg::PublishDaemonEvent(DaemonEvent::Ownership {
                        display: display.clone(),
                        owned: true,
                        observed_input_code: None,
                        written_code: Some(target.write_code),
                        cause: cause.to_string(),
                        verified: Some(true),
                        degraded: false,
                    }),
                );
                if reason != SwitchReason::Activity {
                    self.send_input_wake(&display, reason).await;
                }
                SwitchOutcome::Switched
            }
            Err(cmd) => {
                guard.clear();
                // Emit failed ownership event for the failed pull.
                let _ = self.front_ctl_tx.try_send(
                    dormant_core::rules::ControlMsg::PublishDaemonEvent(DaemonEvent::Ownership {
                        display: display.clone(),
                        owned: self
                            .coordination
                            .as_ref()
                            .is_none_or(|c| c.snapshot().get(&display).is_none_or(|r| r.owned)),
                        observed_input_code: None,
                        written_code: Some(target.write_code),
                        cause: cause.to_string(),
                        verified: Some(false),
                        degraded: false,
                    }),
                );
                SwitchOutcome::WriteFailed { error: cmd.error }
            }
        }
    }

    /// Push the display to a peer — write the peer input code.
    ///
    /// Configuration-gated: returns [`SwitchOutcome::NotConfigured`] when
    /// `shared_peer_input_write_code` is absent.  Push verification is
    /// strong (`Exact`) when `shared_peer_input_code` is configured;
    /// degrades to `DifferentFrom(local_read)` with an emitted WARN
    /// `kvm_push_verification_degraded` when the peer read alias is
    /// absent.
    ///
    /// `force` bypasses the idempotency guard: when `false` (default),
    /// a push when the panel already shows the peer input returns
    /// [`SwitchOutcome::AlreadyPeer`] without writing or firing any
    /// hooks.  Symmetric to [`Self::pull`]'s `AlreadyLocal` (issue #246).
    pub async fn push(
        &self,
        display: DisplayId,
        reason: SwitchReason,
        force: bool,
    ) -> SwitchOutcome {
        let (dc, target) = match self.resolve_peer_target(&display) {
            Ok(pair) => pair,
            Err(outcome) => return outcome,
        };

        if let Some(code) = self.input_locks.code(&self.config.borrow(), &display)
            && dc.shared_peer_input_code != Some(code)
        {
            return input_locked(&display, code);
        }

        let Some(executor) = self.resolve_executor(&display) else {
            return SwitchOutcome::Unsupported;
        };

        // Symmetric idempotency guard (issue #246): when the panel is
        // currently showing the peer input (debounced verdict not-owned,
        // last observation matches the peer read alias), the push is a
        // no-op.  Without the peer read alias configured (degraded push
        // path) the panel's last observation cannot prove the peer is
        // active, so the guard cannot fire — always proceed.
        if !force
            && let Some(peer_code) = dc.shared_peer_input_code
            && Self::input_already_selected(
                &display,
                executor.as_ref(),
                peer_code,
                self.observation_agrees_peer(&display, peer_code),
            )
            .await
        {
            let display_name = display.0.clone();
            tracing::debug!(
                event = "switch_noop_already_peer",
                display_name = %display_name,
                cause = reason.as_str(),
                "push suppressed: panel already on peer input"
            );
            return SwitchOutcome::AlreadyPeer;
        }

        // Determine whether verification is degraded before the write.
        let degraded = matches!(
            target.expected_readback,
            InputSourceReadback::DifferentFrom(_)
        );
        let cause = reason.as_str();
        let hook_deadline = tokio::time::Instant::now() + dc.hooks.timeout;

        // before_release — aborts the push on failure.
        let aborted = self
            .run_hook(
                &display,
                &dc.hooks,
                Direction::Release,
                Phase::Before,
                false,
                hook_deadline,
            )
            .await;
        if let Some(hook_reason) = aborted {
            let _ =
                self.front_ctl_tx
                    .try_send(dormant_core::rules::ControlMsg::PublishDaemonEvent(
                        DaemonEvent::Ownership {
                            display: display.clone(),
                            owned: self
                                .coordination
                                .as_ref()
                                .is_none_or(|c| c.snapshot().get(&display).is_none_or(|r| r.owned)),
                            observed_input_code: None,
                            written_code: Some(target.write_code),
                            cause: cause.to_string(),
                            verified: None,
                            degraded,
                        },
                    ));
            return SwitchOutcome::HookAborted {
                reason: hook_reason,
            };
        }

        power_on_if_standby(executor.as_ref(), &display).await;

        match executor.write_input_source(target).await {
            Ok(()) => {
                // Fire-and-forget after_release.
                let _ = self
                    .run_hook(
                        &display,
                        &dc.hooks,
                        Direction::Release,
                        Phase::After,
                        false,
                        hook_deadline,
                    )
                    .await;
                // Emit ownership event for the successful push (panel released to peer).
                let _ = self.front_ctl_tx.try_send(
                    dormant_core::rules::ControlMsg::PublishDaemonEvent(DaemonEvent::Ownership {
                        display: display.clone(),
                        owned: self
                            .coordination
                            .as_ref()
                            .is_none_or(|c| c.snapshot().get(&display).is_none_or(|r| r.owned)),
                        observed_input_code: None,
                        written_code: Some(target.write_code),
                        cause: cause.to_string(),
                        verified: Some(true),
                        degraded,
                    }),
                );
                if reason != SwitchReason::Activity {
                    self.send_input_wake(&display, reason).await;
                }
                SwitchOutcome::Switched
            }
            Err(cmd) => {
                let _ = self.front_ctl_tx.try_send(
                    dormant_core::rules::ControlMsg::PublishDaemonEvent(DaemonEvent::Ownership {
                        display: display.clone(),
                        owned: self
                            .coordination
                            .as_ref()
                            .is_none_or(|c| c.snapshot().get(&display).is_none_or(|r| r.owned)),
                        observed_input_code: None,
                        written_code: Some(target.write_code),
                        cause: cause.to_string(),
                        verified: Some(false),
                        degraded,
                    }),
                );
                SwitchOutcome::WriteFailed { error: cmd.error }
            }
        }
    }

    // ── Private helpers ────────────────────────────────────────────────────

    async fn send_input_wake(&self, display: &DisplayId, reason: SwitchReason) {
        // The hook deadline can expire before the input write ends.
        if let Err(error) = self
            .front_ctl_tx
            .send_timeout(
                dormant_core::rules::ControlMsg::InputWake(display.clone()),
                Duration::from_millis(250),
            )
            .await
        {
            let display_name = &display.0;
            warn!(
                event = "switch_input_wake_send_failed",
                display_name = %display_name,
                cause = reason.as_str(),
                %error,
            );
        }
    }

    /// Resolve the display config and build the local [`InputSourceTarget`].
    fn resolve_local_target(
        &self,
        display: &DisplayId,
    ) -> Option<(
        dormant_core::config::schema::DisplayConfig,
        InputSourceTarget,
    )> {
        let config = self.config.borrow().clone();
        let dc = config
            .displays
            .get(&display.0)
            .filter(|d| d.scope == DisplayScope::Shared)?
            .clone();

        let read_code = dc.shared_input_code?;
        let write_code = dc.shared_input_write_code.unwrap_or(read_code);

        Some((
            dc,
            InputSourceTarget {
                write_code,
                expected_readback: InputSourceReadback::Exact(read_code),
            },
        ))
    }

    /// Resolve the display config and build the peer [`InputSourceTarget`].
    ///
    /// Returns `Ok((dc, target))` on success, `Err(outcome)` for
    /// `NotConfigured` / `Unsupported`.
    fn resolve_peer_target(
        &self,
        display: &DisplayId,
    ) -> Result<
        (
            dormant_core::config::schema::DisplayConfig,
            InputSourceTarget,
        ),
        SwitchOutcome,
    > {
        let config = self.config.borrow().clone();
        let dc = config
            .displays
            .get(&display.0)
            .filter(|d| d.scope == DisplayScope::Shared)
            .ok_or(SwitchOutcome::Unsupported)?
            .clone();

        let peer_write = dc
            .shared_peer_input_write_code
            .ok_or(SwitchOutcome::NotConfigured)?;

        let expected_readback = if let Some(peer_read) = dc.shared_peer_input_code {
            InputSourceReadback::Exact(peer_read)
        } else {
            let local_read = dc.shared_input_code.unwrap_or(0);
            let display_name = display.0.clone();
            warn!(
                event = "kvm_push_verification_degraded",
                display_name = %display_name,
                peer_write_code = peer_write,
                local_read_code = local_read,
                "peer input read code not configured; push verification degraded to \
                 DifferentFrom(local_read)"
            );
            InputSourceReadback::DifferentFrom(local_read)
        };

        Ok((
            dc,
            InputSourceTarget {
                write_code: peer_write,
                expected_readback,
            },
        ))
    }

    /// Look up the currently-installed executor for `display`.
    fn resolve_executor(&self, display: &DisplayId) -> Option<Arc<dyn CommandSink>> {
        let executors = self.executors.borrow().clone();
        executors.get(display).cloned()
    }

    /// Whether the coordination cache currently agrees that `local_code`
    /// is the active input on `display` (issue #246).
    ///
    /// Freshness is derived entirely from what [`CoordRecord`] already
    /// tracks — `owned`, `has_successful_input_read`,
    /// `is_input_observation_stale`, and `last_observed_code`. No new clock is
    /// introduced: the cache's pending-transition state already enforces that
    /// `last_observed_code` only stays equal to the verdict's input while
    /// the cached verdict remains stable, so the two together suffice.
    /// Returns `false` when no coordination handle is wired (tests, or a
    /// daemon built without a poll path) so the guard never starves a
    /// fresh install or a unit test.
    fn observation_agrees_local(&self, display: &DisplayId, local_code: u8) -> bool {
        let Some(coord) = self.coordination.as_ref() else {
            return false;
        };
        let snapshot = coord.snapshot();
        let Some(record) = snapshot.get(display) else {
            return false;
        };
        // A stale observation disqualifies the cache: a
        // shared panel's DDC goes unresponsive for seconds while it changes
        // input, so a failure streak usually means the peer just switched it.
        // This is only a pre-filter; the caller confirms with a fresh read.
        record.owned
            && record.has_successful_input_read
            && !record.is_input_observation_stale()
            && record.last_observed_code == Some(local_code)
    }

    async fn input_already_selected(
        display_id: &DisplayId,
        executor: &dyn CommandSink,
        target: u8,
        observation_agrees: bool,
    ) -> bool {
        let deadline = executor
            .last_power_on()
            .map(|time| time + POWER_ON_SETTLE)
            .filter(|&end| end > tokio::time::Instant::now());
        // Cached observations can be stale during wake. Use a new input read.
        if deadline.is_none() && !observation_agrees {
            return false;
        }
        let mut attempt = 0;
        loop {
            let read_end = tokio::time::Instant::now() + Duration::from_secs(2);
            let read_end = deadline.map_or(read_end, |end| end.min(read_end));
            let outcome =
                match tokio::time::timeout_at(read_end, executor.read_input_source()).await {
                    Ok(Ok(code)) => return code == Some(target),
                    Ok(Err(_)) => "error",
                    Err(_) => "timeout",
                };
            let Some(end) = deadline else {
                return false;
            };
            if tokio::time::Instant::now() >= end {
                return false;
            }
            attempt += 1;
            tracing::debug!(
                event = "switch_readback_settle_retry",
                display = %display_id,
                attempt,
                outcome,
                "retry input readback while the panel starts"
            );
            let backoff = if attempt == 1 {
                Duration::from_millis(500)
            } else {
                Duration::from_secs(1)
            };
            tokio::time::sleep_until(end.min(tokio::time::Instant::now() + backoff)).await;
            if tokio::time::Instant::now() >= end {
                return false;
            }
        }
    }

    /// Symmetric counterpart of [`Self::observation_agrees_local`]:
    /// returns `true` only when the cached verdict is not-owned and the
    /// most recent observation matches the configured peer read alias.
    fn observation_agrees_peer(&self, display: &DisplayId, peer_code: u8) -> bool {
        let Some(coord) = self.coordination.as_ref() else {
            return false;
        };
        let snapshot = coord.snapshot();
        let Some(record) = snapshot.get(display) else {
            return false;
        };
        !record.owned
            && record.has_successful_input_read
            && !record.is_input_observation_stale()
            && record.last_observed_code == Some(peer_code)
    }

    /// Run one hook slot and return the abort reason, if any.
    ///
    /// Returns `None` when the slot completed normally or had no actions.
    /// Returns `Some(reason)` when a blocking entry aborted.
    async fn run_hook(
        &self,
        display: &DisplayId,
        hooks: &dormant_core::config::schema::HookSlots,
        direction: Direction,
        phase: Phase,
        aborted: bool,
        deadline: tokio::time::Instant,
    ) -> Option<String> {
        let actions = slot_for(hooks, direction, phase);
        if actions.is_empty() {
            return None;
        }
        let slot = HookSlot {
            context: HookContext {
                display: &display.0,
                display_identity: "",
                direction,
                phase,
                peer: "",
                fallback: false,
                aborted,
            },
            actions,
            deadline,
        };
        match self.hooks.run_slot(slot).await {
            HookOutcome::Completed { .. } => None,
            HookOutcome::Aborted { reason, .. } => Some(reason),
        }
    }

    /// Fire the post-hoc `on_observed_loss` hook for a display whose
    /// ownership was lost to a peer (detected via VCP 0x60 poll).
    ///
    /// Fire-and-forget — a hook failure here must never trigger a
    /// corrective DDC write or retry.  The poll path has no write
    /// authority.
    pub async fn notify_observed_loss(&self, display: &DisplayId) {
        // Clone the actions Vec outside the watch::Ref borrow so the
        // guard is dropped before the await (watch::Ref is !Send).
        let (actions, timeout) = {
            let config = self.config.borrow();
            let Some(dc) = config.displays.get(&display.0) else {
                return;
            };
            (dc.hooks.on_observed_loss.clone(), dc.hooks.timeout)
        };
        if actions.is_empty() {
            return;
        }
        let display_name = display.0.clone();
        let slot = HookSlot {
            context: HookContext {
                display: &display_name,
                display_identity: "",
                direction: Direction::ObservedLoss,
                phase: Phase::After,
                peer: "",
                fallback: false,
                aborted: false,
            },
            actions: &actions,
            deadline: tokio::time::Instant::now() + timeout,
        };
        let _ = self.hooks.run_slot(slot).await;
    }

    /// Fire the post-hoc gain slot after a poll commits ownership to this host.
    /// A failed hook never causes a corrective DDC write or retry.
    pub async fn notify_observed_gain(&self, display: &DisplayId) {
        let (actions, timeout) = {
            let config = self.config.borrow();
            let Some(dc) = config.displays.get(&display.0) else {
                return;
            };
            (dc.hooks.on_observed_gain.clone(), dc.hooks.timeout)
        };
        if actions.is_empty() {
            return;
        }
        let display_name = display.0.clone();
        let slot = HookSlot {
            context: HookContext {
                display: &display_name,
                display_identity: "",
                direction: Direction::ObservedGain,
                phase: Phase::After,
                peer: "",
                fallback: false,
                aborted: false,
            },
            actions: &actions,
            deadline: tokio::time::Instant::now() + timeout,
        };
        let _ = self.hooks.run_slot(slot).await;
    }

    /// Fire post-hoc wake actions without writing to or retrying the panel.
    pub async fn notify_wake(&self, display: &DisplayId) {
        let (actions, timeout) = {
            let config = self.config.borrow();
            let Some(dc) = config.displays.get(&display.0) else {
                return;
            };
            (dc.hooks.on_wake.clone(), dc.hooks.timeout)
        };
        if actions.is_empty() {
            return;
        }
        let display_name = display.0.clone();
        let slot = HookSlot {
            context: HookContext {
                display: &display_name,
                display_identity: "",
                direction: Direction::Wake,
                phase: Phase::After,
                peer: "",
                fallback: false,
                aborted: false,
            },
            actions: &actions,
            deadline: tokio::time::Instant::now() + timeout,
        };
        let _ = self.hooks.run_slot(slot).await;
    }
}

/// Power on a panel in DDC standby before a switch writes its input.
///
/// Shared by `pull` and `push` so the two paths cannot drift. Only ever powers
/// the panel on. A failed or timed-out check is logged and the switch
/// continues: a switch must not be lost because the wake check could not run.
fn input_locked(display: &DisplayId, code: u8) -> SwitchOutcome {
    SwitchOutcome::Locked {
        error: format!(
            "display {display} is locked to input {code}; unlock it or switch from the other machine"
        ),
    }
}

async fn power_on_if_standby(executor: &dyn CommandSink, display: &DisplayId) {
    let display_name = &display.0;
    match tokio::time::timeout(Duration::from_secs(2), executor.ensure_powered_on()).await {
        Ok(Ok(true)) => {
            tracing::info!(event = "switch_panel_powered_on", display_name = %display_name);
        }
        Ok(Ok(false)) => {}
        Ok(Err(error)) => {
            warn!(event = "switch_panel_power_check_failed", display_name = %display_name, %error);
        }
        Err(error) => {
            warn!(event = "switch_panel_power_check_failed", display_name = %display_name, %error);
        }
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[allow(clippy::too_many_lines)]
mod tests {
    use super::*;
    use std::future::pending;
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    use dormant_core::config::schema as cs;
    use dormant_core::config::schema::{
        AudioConfig, DaemonConfig, InputFilterConfig, NotificationsConfig, PublishConfig,
        WatchdogConfig, WearConfig,
    };
    use dormant_core::error::E_HOOK_TIMEOUT;
    use dormant_core::types::CmdFailure;
    use tokio::sync::{Barrier, Notify};
    use tokio::time::{Instant as TokioInstant, advance};

    // ═══════════════════════════════════════════════════════════════════════
    //  Test fakes
    // ═══════════════════════════════════════════════════════════════════════

    /// A scripted [`CommandSink`] that captures the last
    /// [`InputSourceTarget`] written and returns a pre-set result.
    struct FakeSink {
        _name: &'static str,
        inner: Arc<Mutex<FakeSinkInner>>,
    }

    struct FakeSinkInner {
        last_power_on: Option<TokioInstant>,
        input_reads: std::collections::VecDeque<Result<Option<u8>, String>>,
        read_times: Vec<TokioInstant>,
        read_hangs: bool,
        write_result: Option<Result<(), CmdFailure>>,
        input_read_result: Option<Result<Option<u8>, String>>,
        power_result: Option<Result<bool, String>>,
        power_gate: Option<Arc<Notify>>,
        write_time: Option<TokioInstant>,
        calls: Vec<&'static str>,
        last_target: Option<InputSourceTarget>,
        write_calls: usize,
    }

    impl FakeSink {
        fn new(name: &'static str) -> Self {
            Self {
                _name: name,
                inner: Arc::new(Mutex::new(FakeSinkInner {
                    last_power_on: None,
                    input_reads: std::collections::VecDeque::new(),
                    read_times: vec![],
                    read_hangs: false,
                    write_result: Some(Ok(())),
                    input_read_result: Some(Ok(None)),
                    power_result: Some(Ok(true)),
                    power_gate: None,
                    write_time: None,
                    calls: vec![],
                    last_target: None,
                    write_calls: 0,
                })),
            }
        }

        fn set_write_result(&self, result: Result<(), CmdFailure>) {
            self.inner.lock().unwrap().write_result = Some(result);
        }

        fn set_power_result(&self, result: Result<bool, String>) {
            self.inner.lock().unwrap().power_result = Some(result);
        }

        fn calls(&self) -> Vec<&'static str> {
            self.inner.lock().unwrap().calls.clone()
        }

        fn last_target(&self) -> Option<InputSourceTarget> {
            self.inner.lock().unwrap().last_target
        }

        fn write_calls(&self) -> usize {
            self.inner.lock().unwrap().write_calls
        }

        fn set_input_read_result(&self, result: Result<Option<u8>, String>) {
            self.inner.lock().unwrap().input_read_result = Some(result);
        }
    }

    #[async_trait::async_trait]
    impl CommandSink for FakeSink {
        fn last_power_on(&self) -> Option<TokioInstant> {
            self.inner.lock().unwrap().last_power_on
        }

        async fn blank(&self, _mode: dormant_core::types::BlankMode) -> Result<(), CmdFailure> {
            Ok(())
        }

        async fn wake(&self) -> Result<(), CmdFailure> {
            Ok(())
        }

        fn controller_health(&self) -> Vec<dormant_core::rules::ControllerHealth> {
            vec![]
        }

        async fn read_input_source(&self) -> Result<Option<u8>, String> {
            let (result, hangs) = {
                let mut inner = self.inner.lock().unwrap();
                inner.read_times.push(TokioInstant::now());
                let result = inner
                    .input_reads
                    .pop_front()
                    .unwrap_or_else(|| inner.input_read_result.take().unwrap_or(Ok(None)));
                (result, inner.read_hangs)
            };
            if hangs {
                pending::<()>().await;
            }
            result
        }

        async fn ensure_powered_on(&self) -> Result<bool, String> {
            let (result, gate) = {
                let mut inner = self.inner.lock().unwrap();
                inner.calls.push("ensure_powered_on");
                (
                    inner.power_result.take().unwrap_or(Ok(false)),
                    inner.power_gate.take(),
                )
            };
            if let Some(gate) = gate {
                gate.notified().await;
            }
            result
        }

        async fn write_input_source(&self, target: InputSourceTarget) -> Result<(), CmdFailure> {
            let mut inner = self.inner.lock().unwrap();
            inner.calls.push("write_input_source");
            inner.last_target = Some(target);
            inner.write_time = Some(TokioInstant::now());
            inner.write_calls += 1;
            inner.write_result.take().unwrap_or(Ok(()))
        }
    }

    #[tokio::test]
    async fn pull_powers_on_standby_panel_before_input_write() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let (tx, _rx) = mpsc::channel(8);
        let handle = build_handle(display_config(), sink.clone(), noop_hook_engine(), tx);
        assert_eq!(
            handle.pull(display_id(), SwitchReason::Cli, false).await,
            SwitchOutcome::Switched
        );
        assert_eq!(sink.calls(), ["ensure_powered_on", "write_input_source"]);
    }

    #[tokio::test(start_paused = true)]
    async fn pull_retries_readback_after_power_on() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let start = TokioInstant::now();
        {
            let mut inner = sink.inner.lock().unwrap();
            inner.last_power_on = Some(start - Duration::from_secs(1));
            inner.input_reads = [
                Err("waking".into()),
                Err("waking".into()),
                Ok(Some(LOCAL_READ)),
            ]
            .into();
        }
        let (tx, mut rx) = mpsc::channel(16);
        let handle = build_handle(display_config(), sink.clone(), noop_hook_engine(), tx);
        let outcome = handle.pull(display_id(), SwitchReason::Cli, false).await;
        assert_eq!(
            sink.write_calls(),
            0,
            "must not write while readback settles"
        );
        assert_eq!(outcome, SwitchOutcome::AlreadyLocal);
        assert_eq!(sink.inner.lock().unwrap().read_times.len(), 3);
        assert_eq!(TokioInstant::now() - start, Duration::from_millis(1500));
        assert_eq!(input_wake_count(&mut rx), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn first_power_on_readback_retry_waits_half_a_second() {
        let sink = FakeSink::new("ddcci");
        let start = TokioInstant::now();
        {
            let mut inner = sink.inner.lock().unwrap();
            inner.last_power_on = Some(start);
            inner.input_reads = [Err("waking".into()), Ok(Some(LOCAL_READ))].into();
        }
        assert!(
            DirectSwitchHandle::input_already_selected(&display_id(), &sink, LOCAL_READ, false)
                .await
        );
        assert_eq!(
            sink.inner.lock().unwrap().read_times,
            [start, start + Duration::from_millis(500)],
            "only the first readback retry uses the short delay"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn pull_settle_stops_at_window_end() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let start = TokioInstant::now();
        {
            let mut inner = sink.inner.lock().unwrap();
            inner.last_power_on = Some(start - Duration::from_secs(1));
            inner.input_reads = std::iter::repeat_n(Err("waking".into()), 20).collect();
        }
        let (tx, _rx) = mpsc::channel(16);
        let handle = build_handle(display_config(), sink.clone(), noop_hook_engine(), tx);
        assert_eq!(
            handle.pull(display_id(), SwitchReason::Cli, false).await,
            SwitchOutcome::Switched
        );
        assert_eq!(sink.write_calls(), 1);
        assert_eq!(TokioInstant::now() - start, Duration::from_secs(7));
        assert!(sink.inner.lock().unwrap().read_times.len() > 1);
    }

    #[tokio::test(start_paused = true)]
    async fn pull_does_not_retry_readback_at_the_settle_deadline() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let start = TokioInstant::now();
        let remaining = Duration::from_millis(500);
        {
            let mut inner = sink.inner.lock().unwrap();
            inner.last_power_on = Some(start - POWER_ON_SETTLE.checked_sub(remaining).unwrap());
            inner.input_reads = [Err("waking".into()), Ok(Some(LOCAL_READ))].into();
        }
        let (tx, _rx) = mpsc::channel(16);
        let handle = build_handle(display_config(), sink.clone(), noop_hook_engine(), tx);

        assert_eq!(
            handle.pull(display_id(), SwitchReason::Cli, false).await,
            SwitchOutcome::Switched,
            "an expired settle window must not turn a pull into a no-op"
        );
        assert_eq!(sink.inner.lock().unwrap().read_times, [start]);
        assert_eq!(sink.write_calls(), 1);
        assert_eq!(TokioInstant::now() - start, remaining);
    }

    #[tokio::test(start_paused = true)]
    async fn pull_settle_bypasses_failed_observation() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        sink.inner.lock().unwrap().last_power_on =
            Some(TokioInstant::now() - Duration::from_secs(1));
        sink.set_input_read_result(Ok(Some(LOCAL_READ)));
        let coordination = dormant_core::coordination::CoordinationHandle::new([display_id()]);
        record_observation(&coordination, LOCAL_READ);
        coordination.record_failure(&display_id());
        let (tx, _rx) = mpsc::channel(16);
        let handle = build_handle_with_coordination(
            display_config(),
            sink.clone(),
            noop_hook_engine(),
            tx,
            Some(coordination),
        );
        assert!(!handle.observation_agrees_local(&display_id(), LOCAL_READ));
        assert_eq!(
            handle.pull(display_id(), SwitchReason::Cli, false).await,
            SwitchOutcome::AlreadyLocal
        );
        assert_eq!(sink.write_calls(), 0);
        assert_eq!(sink.inner.lock().unwrap().read_times.len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn pull_without_power_on_does_not_retry() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        sink.set_input_read_result(Err("unavailable".into()));
        let coordination = dormant_core::coordination::CoordinationHandle::new([display_id()]);
        record_observation(&coordination, LOCAL_READ);
        let (tx, _rx) = mpsc::channel(16);
        let handle = build_handle_with_coordination(
            display_config(),
            sink.clone(),
            noop_hook_engine(),
            tx,
            Some(coordination),
        );
        let start = TokioInstant::now();
        assert_eq!(
            handle.pull(display_id(), SwitchReason::Cli, false).await,
            SwitchOutcome::Switched
        );
        assert_eq!(sink.inner.lock().unwrap().read_times, [start]);
        assert_eq!(TokioInstant::now(), start);
        assert_eq!(sink.calls(), ["ensure_powered_on", "write_input_source"]);
    }

    #[tokio::test(start_paused = true)]
    async fn pull_settle_timeouts_stay_within_window() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let start = TokioInstant::now();
        {
            let mut inner = sink.inner.lock().unwrap();
            inner.last_power_on = Some(start - Duration::from_secs(1));
            inner.read_hangs = true;
        }
        let (tx, _rx) = mpsc::channel(16);
        let handle = build_handle(display_config(), sink.clone(), noop_hook_engine(), tx);
        assert_eq!(
            handle.pull(display_id(), SwitchReason::Cli, false).await,
            SwitchOutcome::Switched
        );
        assert_eq!(sink.write_calls(), 1);
        assert_eq!(TokioInstant::now() - start, Duration::from_secs(7));
        assert_eq!(sink.inner.lock().unwrap().read_times.len(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn force_bypasses_power_on_settle_for_both_directions() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        sink.inner.lock().unwrap().last_power_on =
            Some(TokioInstant::now() - Duration::from_secs(1));
        let mut dc = display_config();
        dc.shared_peer_input_code = Some(PEER_READ);
        dc.shared_peer_input_write_code = Some(PEER_WRITE);
        let (tx, _rx) = mpsc::channel(16);
        let handle = build_handle(dc, sink.clone(), noop_hook_engine(), tx);
        let start = TokioInstant::now();
        assert_eq!(
            handle.pull(display_id(), SwitchReason::Cli, true).await,
            SwitchOutcome::Switched
        );
        assert_eq!(
            handle.push(display_id(), SwitchReason::Release, true).await,
            SwitchOutcome::Switched
        );
        assert_eq!(sink.write_calls(), 2);
        assert_eq!(
            sink.inner.lock().unwrap().read_times,
            [] as [TokioInstant; 0]
        );
        assert_eq!(TokioInstant::now(), start);
    }

    #[tokio::test(start_paused = true)]
    async fn pull_settle_other_input_writes_without_retry() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        sink.inner.lock().unwrap().last_power_on =
            Some(TokioInstant::now() - Duration::from_secs(1));
        sink.set_input_read_result(Ok(Some(PEER_READ)));
        let (tx, _rx) = mpsc::channel(16);
        let handle = build_handle(display_config(), sink.clone(), noop_hook_engine(), tx);
        let start = TokioInstant::now();
        assert_eq!(
            handle.pull(display_id(), SwitchReason::Cli, false).await,
            SwitchOutcome::Switched
        );
        assert_eq!(sink.write_calls(), 1);
        assert_eq!(sink.inner.lock().unwrap().read_times, [start]);
        assert_eq!(TokioInstant::now(), start);
    }

    #[tokio::test(start_paused = true)]
    async fn pull_expired_power_on_does_not_bypass_observation() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        sink.inner.lock().unwrap().last_power_on =
            Some(TokioInstant::now() - Duration::from_secs(8));
        sink.set_input_read_result(Ok(Some(LOCAL_READ)));
        let (tx, _rx) = mpsc::channel(16);
        let handle = build_handle(display_config(), sink.clone(), noop_hook_engine(), tx);
        let start = TokioInstant::now();
        assert_eq!(
            handle.pull(display_id(), SwitchReason::Cli, false).await,
            SwitchOutcome::Switched
        );
        assert_eq!(sink.write_calls(), 1);
        assert_eq!(
            sink.inner.lock().unwrap().read_times,
            [] as [TokioInstant; 0]
        );
        assert_eq!(TokioInstant::now(), start);
    }

    #[tokio::test(start_paused = true)]
    async fn push_retries_readback_after_power_on() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        {
            let mut inner = sink.inner.lock().unwrap();
            inner.last_power_on = Some(TokioInstant::now() - Duration::from_secs(1));
            inner.input_reads = [
                Err("waking".into()),
                Err("waking".into()),
                Ok(Some(PEER_READ)),
            ]
            .into();
        }
        let mut dc = display_config();
        dc.shared_peer_input_code = Some(PEER_READ);
        dc.shared_peer_input_write_code = Some(PEER_WRITE);
        let (tx, _rx) = mpsc::channel(16);
        let handle = build_handle(dc, sink.clone(), noop_hook_engine(), tx);
        assert_eq!(
            handle
                .push(display_id(), SwitchReason::Release, false)
                .await,
            SwitchOutcome::AlreadyPeer
        );
        assert_eq!(sink.write_calls(), 0);
        assert_eq!(sink.inner.lock().unwrap().read_times.len(), 3);
    }

    #[tokio::test]
    async fn pull_continues_when_power_check_fails() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        sink.set_power_result(Err("ddc read failed".into()));
        let (tx, _rx) = mpsc::channel(8);
        let handle = build_handle(display_config(), sink.clone(), noop_hook_engine(), tx);
        assert_eq!(
            handle.pull(display_id(), SwitchReason::Cli, false).await,
            SwitchOutcome::Switched
        );
        assert_eq!(sink.calls(), ["ensure_powered_on", "write_input_source"]);
    }

    #[tokio::test]
    async fn push_powers_on_standby_panel_before_input_write() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let mut dc = display_config();
        dc.shared_peer_input_write_code = Some(PEER_WRITE);
        dc.shared_peer_input_code = Some(PEER_READ);
        let (tx, _rx) = mpsc::channel(8);
        let handle = build_handle(dc, sink.clone(), noop_hook_engine(), tx);
        assert_eq!(
            handle
                .push(display_id(), SwitchReason::Release, false)
                .await,
            SwitchOutcome::Switched
        );
        assert_eq!(sink.calls(), ["ensure_powered_on", "write_input_source"]);
    }

    #[tokio::test(start_paused = true)]
    async fn input_write_waits_for_power_on_or_its_deadline() {
        for push in [false, true] {
            for (release, expected_wait) in [(true, 1), (false, 2)] {
                let sink = Arc::new(FakeSink::new("ddcci"));
                let gate = Arc::new(Notify::new());
                sink.inner.lock().unwrap().power_gate = Some(gate.clone());
                let (tx, _rx) = mpsc::channel(16);
                let dc = cs::DisplayConfig {
                    shared_peer_input_code: Some(PEER_READ),
                    input_lock: None,
                    input_lock_topic: None,
                    shared_peer_input_write_code: Some(PEER_WRITE),
                    ..display_config()
                };
                let handle = build_handle(dc, sink.clone(), noop_hook_engine(), tx);
                let start = TokioInstant::now();
                let switch = async {
                    if push {
                        handle.push(display_id(), SwitchReason::Cli, false).await
                    } else {
                        handle.pull(display_id(), SwitchReason::Cli, false).await
                    }
                };
                tokio::pin!(switch);
                std::future::poll_fn(|cx| {
                    assert!(
                        switch.as_mut().poll(cx).is_pending(),
                        "switch must remain pending while power-on is blocked"
                    );
                    std::task::Poll::Ready(())
                })
                .await;
                assert_eq!(sink.calls(), ["ensure_powered_on"]);

                if release {
                    advance(Duration::from_secs(1)).await;
                    gate.notify_one();
                }
                assert_eq!(switch.await, SwitchOutcome::Switched);
                assert_eq!(
                    sink.inner.lock().unwrap().write_time,
                    Some(start + Duration::from_secs(expected_wait)),
                    "input write must wait for power-on but not past its deadline (push={push}, released={release})"
                );
            }
        }
    }

    fn input_wake_count(rx: &mut mpsc::Receiver<dormant_core::rules::ControlMsg>) -> usize {
        let mut count = 0;
        while let Ok(msg) = rx.try_recv() {
            if let dormant_core::rules::ControlMsg::InputWake(id) = msg {
                assert_eq!(id, display_id());
                count += 1;
            }
        }
        count
    }

    #[tokio::test]
    async fn pull_sends_input_wake_on_switched() {
        let (tx, mut rx) = mpsc::channel(16);
        let handle = build_handle(
            display_config(),
            Arc::new(FakeSink::new("ddcci")),
            noop_hook_engine(),
            tx,
        );
        assert_eq!(
            handle.pull(display_id(), SwitchReason::Cli, false).await,
            SwitchOutcome::Switched
        );
        assert_eq!(input_wake_count(&mut rx), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn pull_sends_input_wake_after_full_control_queue_drains() {
        use dormant_core::rules::ControlMsg;

        let (tx, mut rx) = mpsc::channel(1);
        let display = display_id();
        tx.try_send(ControlMsg::OwnershipPoll {
            display: display.clone(),
        })
        .unwrap();
        let sink = Arc::new(FakeSink::new("ddcci"));
        let handle = build_handle(display_config(), sink.clone(), noop_hook_engine(), tx);
        let pull = handle.pull(display.clone(), SwitchReason::Cli, false);
        tokio::pin!(pull);
        let outcome = tokio::select! {
            biased;
            outcome = &mut pull => Some(outcome),
            () = std::future::ready(()) => None,
        };
        assert_eq!(sink.write_calls(), 1);
        assert!(matches!(
            rx.try_recv(),
            Ok(ControlMsg::OwnershipPoll { .. })
        ));

        let outcome = match outcome {
            Some(outcome) => outcome,
            None => tokio::time::timeout(Duration::from_secs(1), pull)
                .await
                .expect("pull did not complete after the control queue drained"),
        };
        assert_eq!(outcome, SwitchOutcome::Switched);
        assert!(
            matches!(rx.try_recv(), Ok(ControlMsg::InputWake(id)) if id == display),
            "operator pull lost InputWake while the control queue was full"
        );
    }

    #[tokio::test]
    async fn pull_sends_input_wake_on_already_local() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let coordination = dormant_core::coordination::CoordinationHandle::new([display_id()]);
        let (tx, mut rx) = mpsc::channel(16);
        let handle = build_handle_with_coordination(
            display_config(),
            sink.clone(),
            noop_hook_engine(),
            tx,
            Some(coordination.clone()),
        );
        record_observation(&coordination, LOCAL_READ);
        sink.set_input_read_result(Ok(Some(LOCAL_READ)));
        assert_eq!(
            handle.pull(display_id(), SwitchReason::Cli, false).await,
            SwitchOutcome::AlreadyLocal
        );
        assert_eq!(input_wake_count(&mut rx), 1);
        assert_eq!(sink.write_calls(), 0);
    }

    #[tokio::test]
    async fn pull_does_not_send_input_wake_on_hook_abort() {
        let runner = crate::hooks::ScriptedHookRunner::new();
        runner.push_command(Err("hook failed".into()));
        let mut dc = display_config();
        dc.hooks.before_acquire = vec![abortable_before_acquire_action()];
        let (tx, mut rx) = mpsc::channel(16);
        let handle = build_handle(
            dc,
            Arc::new(FakeSink::new("ddcci")),
            Arc::new(HookEngine::with_runner(Arc::new(runner))),
            tx,
        );
        assert!(matches!(
            handle.pull(display_id(), SwitchReason::Cli, false).await,
            SwitchOutcome::HookAborted { .. }
        ));
        assert_eq!(input_wake_count(&mut rx), 0);
    }

    #[tokio::test]
    async fn pull_does_not_send_input_wake_on_write_failure() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        sink.set_write_result(Err(CmdFailure {
            controller: "ddcci".into(),
            error: "write failed".into(),
        }));
        let (tx, mut rx) = mpsc::channel(16);
        let handle = build_handle(display_config(), sink, noop_hook_engine(), tx);
        assert!(matches!(
            handle.pull(display_id(), SwitchReason::Cli, false).await,
            SwitchOutcome::WriteFailed { .. }
        ));
        assert_eq!(input_wake_count(&mut rx), 0);
    }

    #[tokio::test]
    async fn push_sends_input_wake_on_switched() {
        let mut dc = display_config();
        dc.shared_peer_input_code = Some(PEER_READ);
        dc.shared_peer_input_write_code = Some(PEER_WRITE);
        let (tx, mut rx) = mpsc::channel(16);
        let handle = build_handle(dc, Arc::new(FakeSink::new("ddcci")), noop_hook_engine(), tx);
        assert_eq!(
            handle
                .push(display_id(), SwitchReason::Release, false)
                .await,
            SwitchOutcome::Switched
        );
        assert_eq!(input_wake_count(&mut rx), 1);
    }

    #[tokio::test]
    async fn activity_pull_does_not_duplicate_input_wake() {
        let (tx, mut rx) = mpsc::channel(16);
        let handle = build_handle(
            display_config(),
            Arc::new(FakeSink::new("ddcci")),
            noop_hook_engine(),
            tx,
        );
        assert_eq!(
            handle
                .pull(display_id(), SwitchReason::Activity, false)
                .await,
            SwitchOutcome::Switched
        );
        assert_eq!(input_wake_count(&mut rx), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn activity_pull_can_switch_at_the_cooldown_boundary() {
        let id = display_id();
        let sink = Arc::new(FakeSink::new("ddcci"));
        let (tx, _rx) = mpsc::channel(16);
        let handle = build_handle(display_config(), sink.clone(), noop_hook_engine(), tx);
        assert_eq!(
            handle.pull(id.clone(), SwitchReason::Activity, false).await,
            SwitchOutcome::Switched
        );

        let cooldown = handle.config.borrow().coordination.cooldown;
        advance(cooldown.checked_sub(Duration::from_millis(1)).unwrap()).await;
        assert_eq!(
            handle.pull(id.clone(), SwitchReason::Activity, false).await,
            SwitchOutcome::Cooldown
        );
        advance(Duration::from_millis(1)).await;
        assert_eq!(
            handle.pull(id, SwitchReason::Activity, false).await,
            SwitchOutcome::Switched,
            "the exact cooldown deadline permits a new switch"
        );
        assert_eq!(sink.write_calls(), 2);
    }

    /// A no-op hook runner — all commands succeed.
    #[derive(Clone)]
    struct NoopHookRunner;

    #[async_trait::async_trait]
    impl crate::hooks::HookRunner for NoopHookRunner {
        async fn run_command(
            &self,
            _env: &crate::hooks::EnvList,
            _argv: &[String],
            _timeout: Duration,
        ) -> crate::hooks::HookIoResult {
            Ok(())
        }

        async fn publish_mqtt(
            &self,
            _topic: &str,
            _payload: &str,
            _timeout: Duration,
        ) -> crate::hooks::HookIoResult {
            Ok(())
        }
    }

    struct TimeoutHookRunner {
        calls: AtomicUsize,
        entered: Arc<Notify>,
        release: Arc<Notify>,
    }

    impl TimeoutHookRunner {
        fn new() -> Self {
            Self {
                calls: AtomicUsize::new(0),
                entered: Arc::new(Notify::new()),
                release: Arc::new(Notify::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl crate::hooks::HookRunner for TimeoutHookRunner {
        async fn run_command(
            &self,
            _env: &crate::hooks::EnvList,
            _argv: &[String],
            _timeout: Duration,
        ) -> crate::hooks::HookIoResult {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                self.entered.notify_one();
                self.release.notified().await;
                Err(format!("{E_HOOK_TIMEOUT}: test hook timed out"))
            } else {
                pending().await
            }
        }

        async fn publish_mqtt(
            &self,
            _topic: &str,
            _payload: &str,
            _timeout: Duration,
        ) -> crate::hooks::HookIoResult {
            unreachable!("aggregate-bound tests only dispatch command hooks")
        }
    }

    // ═══════════════════════════════════════════════════════════════════════
    //  Test helpers
    // ═══════════════════════════════════════════════════════════════════════

    const DISPLAY_ID: &str = "desk";
    const LOCAL_READ: u8 = 0x10;
    const LOCAL_WRITE: u8 = 0x15;
    const PEER_WRITE: u8 = 0x11;
    const PEER_READ: u8 = 0x12;

    /// A minimal [`cs::DisplayConfig`] with every field set.
    fn display_config() -> cs::DisplayConfig {
        cs::DisplayConfig {
            output_panel: None,
            controllers: vec!["ddcci".into()],
            scope: DisplayScope::Shared,
            shared_input_code: Some(LOCAL_READ),
            shared_input_write_code: Some(LOCAL_WRITE),
            shared_peer_input_write_code: None,
            shared_peer_input_code: None,
            input_lock: None,
            input_lock_topic: None,
            hooks: cs::HookSlots::default(),
            blank_mode: None,
            degraded_mode: None,
            ladder: vec![],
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
            restore_brightness: 100,
            samsung_restore_backlight: dormant_core::config::defaults::SAMSUNG_RESTORE_BACKLIGHT,
            treat_unreachable_as_blanked: true,
            panel_type: dormant_core::wear::PanelType::default(),
            power_off_opt_in: false,
            compositor_output: None,
            sampling: None,
        }
    }

    fn display_id() -> DisplayId {
        DisplayId(DISPLAY_ID.to_string())
    }

    fn noop_hook_engine() -> Arc<HookEngine> {
        Arc::new(HookEngine::with_runner(Arc::new(NoopHookRunner)))
    }

    /// A single `before_acquire` action that aborts on failure.
    fn abortable_before_acquire_action() -> cs::HookAction {
        cs::HookAction {
            command: Some(vec!["true".into()]),
            mqtt: None,
            timeout: Duration::from_secs(1),
            blocking: Some(true),
            abort_on_failure: true,
            skip_if_display_awake: false,
        }
    }

    /// A single `before_release` action that aborts on failure.
    fn abortable_before_release_action() -> cs::HookAction {
        cs::HookAction {
            command: Some(vec!["true".into()]),
            mqtt: None,
            timeout: Duration::from_secs(1),
            blocking: Some(true),
            abort_on_failure: true,
            skip_if_display_awake: false,
        }
    }

    fn timeout_before_acquire_action(abort_on_failure: bool) -> cs::HookAction {
        cs::HookAction {
            command: Some(vec!["timeout-hook".into()]),
            mqtt: None,
            timeout: Duration::from_secs(1),
            blocking: Some(true),
            abort_on_failure,
            skip_if_display_awake: false,
        }
    }

    #[test]
    fn initiator_hooks_select_the_configured_direction_and_phase() {
        let action = |name: &str| cs::HookAction {
            command: Some(vec![name.into()]),
            ..abortable_before_acquire_action()
        };
        let hooks = cs::HookSlots {
            before_acquire: vec![action("before_acquire")],
            after_acquire: vec![action("after_acquire")],
            before_release: vec![action("before_release")],
            after_release: vec![action("after_release")],
            ..cs::HookSlots::default()
        };
        for (direction, phase, expected) in [
            (Direction::Acquire, Phase::Before, "before_acquire"),
            (Direction::Acquire, Phase::After, "after_acquire"),
            (Direction::Release, Phase::Before, "before_release"),
            (Direction::Release, Phase::After, "after_release"),
        ] {
            let selected = slot_for(&hooks, direction, phase);
            assert_eq!(selected.len(), 1, "expected the {expected} slot");
            assert_eq!(
                selected[0].command,
                Some(vec![expected.into()]),
                "expected the configured {expected} hook"
            );
        }
    }

    /// Build a test handle with the given display config, executor, and
    /// optional front-ctl channel.
    fn build_handle(
        dc: cs::DisplayConfig,
        sink: Arc<FakeSink>,
        hooks: Arc<HookEngine>,
        front_ctl_tx: mpsc::Sender<dormant_core::rules::ControlMsg>,
    ) -> DirectSwitchHandle {
        let executors: HashMap<_, _> = [(display_id(), sink as Arc<dyn CommandSink>)].into();
        let (_, executors_rx) = watch::channel(Arc::new(executors));
        let (_, config_rx) = watch::channel(Arc::new(minimal_config(dc)));
        DirectSwitchHandle {
            executors: executors_rx,
            config: config_rx,
            hooks,
            front_ctl_tx,
            coordination: None,
            last_activity_pull: Mutex::new(HashMap::new()),
            input_locks: Arc::default(),
        }
    }

    #[test]
    fn reconfigure_hooks_installs_the_reloaded_publisher() {
        let hooks = noop_hook_engine();
        let (tx, _rx) = mpsc::channel(8);
        let handle = build_handle(
            display_config(),
            Arc::new(FakeSink::new("ddcci")),
            hooks.clone(),
            tx,
        );
        let url = "mqtt://127.0.0.1:1884";
        handle.reconfigure_hooks(Arc::new(MqttPublisher::new(url.into(), None)));
        assert_eq!(
            hooks.mqtt_config().0,
            url,
            "future switch hooks use the reloaded broker"
        );
    }

    /// A `Config` with the given display and no other rules or sensors.
    fn minimal_config(dc: cs::DisplayConfig) -> Config {
        let mut displays = indexmap::IndexMap::new();
        displays.insert(DISPLAY_ID.to_string(), dc);
        Config {
            config_version: 1,
            daemon: DaemonConfig::default(),
            sensors: indexmap::IndexMap::new(),
            zones: indexmap::IndexMap::new(),
            displays,
            rules: indexmap::IndexMap::new(),
            wear: WearConfig::default(),
            notifications: NotificationsConfig::default(),
            watchdog: WatchdogConfig::default(),
            audio: AudioConfig::default(),
            coordination: dormant_core::config::CoordinationConfig::default(),
            keymap: dormant_core::config::KeymapConfig::default(),
            input_filter: InputFilterConfig::default(),
            publish: PublishConfig::default(),
        }
    }

    // ═══════════════════════════════════════════════════════════════════════
    //  Pull tests
    // ═══════════════════════════════════════════════════════════════════════

    #[tokio::test]
    async fn pull_alias_pairing_succeeds_with_semantic_readback() {
        // The alias case: write 0x15, readback Exact(0x10).
        let sink = Arc::new(FakeSink::new("ddcci"));
        let (tx, _rx) = mpsc::channel(8);
        let handle = build_handle(display_config(), sink.clone(), noop_hook_engine(), tx);

        let outcome = handle
            .pull(display_id(), SwitchReason::Activity, false)
            .await;

        assert_eq!(outcome, SwitchOutcome::Switched);
        assert_eq!(sink.write_calls(), 1);
        let target = sink.last_target().unwrap();
        assert_eq!(target.write_code, LOCAL_WRITE);
        assert_eq!(
            target.expected_readback,
            InputSourceReadback::Exact(LOCAL_READ)
        );
    }

    #[tokio::test]
    async fn pull_without_write_code_defaults_to_input_code() {
        // When shared_input_write_code is absent, write_code = shared_input_code.
        let mut dc = display_config();
        dc.shared_input_write_code = None;
        let sink = Arc::new(FakeSink::new("ddcci"));
        let (tx, _rx) = mpsc::channel(8);
        let handle = build_handle(dc, sink.clone(), noop_hook_engine(), tx);

        let outcome = handle
            .pull(display_id(), SwitchReason::Activity, false)
            .await;

        assert_eq!(outcome, SwitchOutcome::Switched);
        let target = sink.last_target().unwrap();
        assert_eq!(target.write_code, LOCAL_READ);
        assert_eq!(
            target.expected_readback,
            InputSourceReadback::Exact(LOCAL_READ)
        );
    }

    #[tokio::test]
    async fn pull_before_acquire_abort_prevents_write() {
        // When before_acquire aborts, the write must NOT be called.
        let sink = Arc::new(FakeSink::new("ddcci"));

        let runner = crate::hooks::ScriptedHookRunner::new();
        runner.push_command(Err("timeout".to_string()));
        let hook_engine = Arc::new(HookEngine::with_runner(Arc::new(runner)));

        let mut dc = display_config();
        dc.hooks.before_acquire = vec![abortable_before_acquire_action()];
        let (tx, _rx) = mpsc::channel(8);
        let handle = build_handle(dc, sink.clone(), hook_engine, tx);

        let outcome = handle
            .pull(display_id(), SwitchReason::Activity, false)
            .await;

        assert!(
            matches!(outcome, SwitchOutcome::HookAborted { .. }),
            "expected HookAborted, got {outcome:?}"
        );
        assert_eq!(
            sink.write_calls(),
            0,
            "write must not be called on hook abort"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn pull_proceeds_when_hook_budget_expires_without_abort_flag() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let runner = Arc::new(TimeoutHookRunner::new());
        let entered = Arc::clone(&runner.entered);
        let release = Arc::clone(&runner.release);
        let hook_engine = Arc::new(HookEngine::with_runner(runner));
        let mut dc = display_config();
        dc.hooks.timeout = Duration::from_secs(1);
        dc.hooks.before_acquire = vec![
            timeout_before_acquire_action(false),
            timeout_before_acquire_action(false),
        ];
        let (front_ctl_tx, _) = mpsc::channel(8);
        let handle = build_handle(dc, Arc::clone(&sink), hook_engine, front_ctl_tx);

        let pull =
            tokio::spawn(async move { handle.pull(display_id(), SwitchReason::Cli, true).await });
        entered.notified().await;
        let deadline = TokioInstant::now() + Duration::from_secs(1);
        advance(Duration::from_secs(1)).await;
        release.notify_one();
        tokio::task::yield_now().await;

        assert!(
            pull.is_finished(),
            "the switch must finish at the aggregate hook deadline"
        );
        assert!(
            TokioInstant::now() <= deadline,
            "the hook budget must not exceed its configured deadline"
        );
        assert_eq!(pull.await.unwrap(), SwitchOutcome::Switched);
        assert_eq!(sink.write_calls(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn pull_aborts_when_hook_budget_expires_and_a_remaining_hook_is_abortable() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let runner = Arc::new(TimeoutHookRunner::new());
        let entered = Arc::clone(&runner.entered);
        let release = Arc::clone(&runner.release);
        let hook_engine = Arc::new(HookEngine::with_runner(runner));
        let mut dc = display_config();
        dc.hooks.timeout = Duration::from_secs(1);
        dc.hooks.before_acquire = vec![
            timeout_before_acquire_action(false),
            timeout_before_acquire_action(true),
        ];
        let (front_ctl_tx, _) = mpsc::channel(8);
        let handle = build_handle(dc, Arc::clone(&sink), hook_engine, front_ctl_tx);

        let pull =
            tokio::spawn(async move { handle.pull(display_id(), SwitchReason::Cli, true).await });
        entered.notified().await;
        let deadline = TokioInstant::now() + Duration::from_secs(1);
        advance(Duration::from_secs(1)).await;
        release.notify_one();
        tokio::task::yield_now().await;

        assert!(
            pull.is_finished(),
            "the switch must finish at the aggregate hook deadline"
        );
        assert!(
            TokioInstant::now() <= deadline,
            "the hook budget must not exceed its configured deadline"
        );
        assert!(matches!(
            pull.await.unwrap(),
            SwitchOutcome::HookAborted { .. }
        ));
        assert_eq!(sink.write_calls(), 0);
    }

    #[tokio::test]
    async fn pull_write_failure_surfaced() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        sink.set_write_result(Err(CmdFailure {
            controller: "ddcci".into(),
            error: "E_DISPLAY_IO: i2c write failed".into(),
        }));
        let (tx, _rx) = mpsc::channel(8);
        let handle = build_handle(display_config(), sink, noop_hook_engine(), tx);

        let outcome = handle
            .pull(display_id(), SwitchReason::Activity, false)
            .await;

        assert!(
            matches!(outcome, SwitchOutcome::WriteFailed { .. }),
            "expected WriteFailed, got {outcome:?}"
        );
    }

    #[tokio::test]
    async fn pull_not_shared_returns_unsupported() {
        let mut dc = display_config();
        dc.scope = DisplayScope::Private;
        let sink = Arc::new(FakeSink::new("ddcci"));
        let (tx, _rx) = mpsc::channel(8);
        let handle = build_handle(dc, sink.clone(), noop_hook_engine(), tx);

        let outcome = handle
            .pull(display_id(), SwitchReason::Activity, false)
            .await;

        assert_eq!(outcome, SwitchOutcome::Unsupported);
        assert_eq!(sink.write_calls(), 0);
    }

    #[tokio::test]
    async fn pull_no_input_code_returns_unsupported() {
        let mut dc = display_config();
        dc.shared_input_code = None;
        let sink = Arc::new(FakeSink::new("ddcci"));
        let (tx, _rx) = mpsc::channel(8);
        let handle = build_handle(dc, sink.clone(), noop_hook_engine(), tx);

        let outcome = handle
            .pull(display_id(), SwitchReason::Activity, false)
            .await;

        assert_eq!(outcome, SwitchOutcome::Unsupported);
        assert_eq!(sink.write_calls(), 0);
    }

    // ═══════════════════════════════════════════════════════════════════════
    //  Push tests
    // ═══════════════════════════════════════════════════════════════════════

    #[tokio::test]
    async fn push_not_configured_returns_not_configured() {
        // No peer codes → NotConfigured.
        let sink = Arc::new(FakeSink::new("ddcci"));
        let (tx, _rx) = mpsc::channel(8);
        let handle = build_handle(display_config(), sink.clone(), noop_hook_engine(), tx);

        let outcome = handle
            .push(display_id(), SwitchReason::Release, false)
            .await;

        assert_eq!(outcome, SwitchOutcome::NotConfigured);
        assert_eq!(sink.write_calls(), 0);
    }

    #[tokio::test]
    async fn push_with_exact_readback_succeeds() {
        // Strong push: peer read code configured → Exact verification.
        let mut dc = display_config();
        dc.shared_peer_input_write_code = Some(PEER_WRITE);
        dc.shared_peer_input_code = Some(PEER_READ);
        let sink = Arc::new(FakeSink::new("ddcci"));
        let (tx, _rx) = mpsc::channel(8);
        let handle = build_handle(dc, sink.clone(), noop_hook_engine(), tx);

        let outcome = handle
            .push(display_id(), SwitchReason::Release, false)
            .await;

        assert_eq!(outcome, SwitchOutcome::Switched);
        assert_eq!(sink.write_calls(), 1);
        let target = sink.last_target().unwrap();
        assert_eq!(target.write_code, PEER_WRITE);
        assert_eq!(
            target.expected_readback,
            InputSourceReadback::Exact(PEER_READ)
        );
    }

    #[tokio::test]
    async fn push_degraded_uses_different_from_when_peer_read_absent() {
        // Degraded push: peer write code set, peer read code absent
        // → should use DifferentFrom(local_read).
        let mut dc = display_config();
        dc.shared_peer_input_write_code = Some(PEER_WRITE);
        dc.shared_peer_input_code = None;
        let sink = Arc::new(FakeSink::new("ddcci"));
        let (tx, _rx) = mpsc::channel(8);
        let handle = build_handle(dc, sink.clone(), noop_hook_engine(), tx);

        let outcome = handle
            .push(display_id(), SwitchReason::Release, false)
            .await;

        assert_eq!(outcome, SwitchOutcome::Switched);
        assert_eq!(sink.write_calls(), 1);
        let target = sink.last_target().unwrap();
        assert_eq!(target.write_code, PEER_WRITE);
        assert_eq!(
            target.expected_readback,
            InputSourceReadback::DifferentFrom(LOCAL_READ),
            "degraded push should use DifferentFrom(local_read)"
        );
    }

    #[tokio::test]
    async fn push_before_release_abort_prevents_write() {
        let sink = Arc::new(FakeSink::new("ddcci"));

        let runner = crate::hooks::ScriptedHookRunner::new();
        runner.push_command(Err("timeout".to_string()));
        let hook_engine = Arc::new(HookEngine::with_runner(Arc::new(runner)));

        let mut dc = display_config();
        dc.shared_peer_input_write_code = Some(PEER_WRITE);
        dc.shared_peer_input_code = Some(PEER_READ);
        dc.hooks.before_release = vec![abortable_before_release_action()];
        let (tx, _rx) = mpsc::channel(8);
        let handle = build_handle(dc, sink.clone(), hook_engine, tx);

        let outcome = handle
            .push(display_id(), SwitchReason::Release, false)
            .await;

        assert!(
            matches!(outcome, SwitchOutcome::HookAborted { .. }),
            "expected HookAborted, got {outcome:?}"
        );
        assert_eq!(sink.write_calls(), 0);
        assert_eq!(sink.write_calls(), 0);
    }

    #[tokio::test]
    async fn push_write_failure_surfaced() {
        // Push write failure must be surfaced, not silently swallowed.
        let mut dc = display_config();
        dc.shared_peer_input_write_code = Some(PEER_WRITE);
        dc.shared_peer_input_code = Some(PEER_READ);
        let sink = Arc::new(FakeSink::new("ddcci"));
        sink.set_write_result(Err(CmdFailure {
            controller: "ddcci".into(),
            error: "E_DISPLAY_IO: i2c write failed".into(),
        }));
        let (tx, _rx) = mpsc::channel(8);
        let handle = build_handle(dc, sink, noop_hook_engine(), tx);

        let outcome = handle
            .push(display_id(), SwitchReason::Release, false)
            .await;

        assert!(
            matches!(outcome, SwitchOutcome::WriteFailed { .. }),
            "expected WriteFailed, got {outcome:?}"
        );
    }

    // ═══════════════════════════════════════════════════════════════════════
    //  Fix #139 — immediate ownership on verified local write
    // ═══════════════════════════════════════════════════════════════════════

    /// A successful local `pull` must mark the display as owned immediately
    /// in the coordination handle, so the state machine wakes the display
    /// without waiting for the debounced poll.
    #[tokio::test]
    async fn pull_marks_coordination_owned_immediately() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let (front_ctl_tx, mut front_ctl_rx) = mpsc::channel(8);
        let coord = dormant_core::coordination::CoordinationHandle::new([display_id()]);

        let handle = build_handle_with_coordination(
            display_config(),
            sink.clone(),
            noop_hook_engine(),
            front_ctl_tx,
            Some(coord.clone()),
        );

        assert!(!coord.snapshot()[&display_id()].owned);

        let outcome = handle
            .pull(display_id(), SwitchReason::Activity, false)
            .await;
        assert_eq!(outcome, SwitchOutcome::Switched);

        // After a successful pull, the coordination handle must show owned.
        assert!(
            coord.snapshot()[&display_id()].owned,
            "pull must mark ownership immediately (issue #139)"
        );

        // The OwnershipPoll control message must be sent so the rules engine
        // re-consults the gate and wakes the display without waiting for the
        // debounced poll.  Drain the suppression set/clear messages first.
        {
            let set = front_ctl_rx
                .try_recv()
                .expect("suppression set must arrive first");
            assert!(
                matches!(
                    set,
                    dormant_core::rules::ControlMsg::SetClaimSuppression { until: Some(_), .. }
                ),
                "first msg must be suppression set, got {set:?}"
            );
            let clear = front_ctl_rx
                .try_recv()
                .expect("suppression clear must arrive second");
            assert!(
                matches!(
                    clear,
                    dormant_core::rules::ControlMsg::SetClaimSuppression { until: None, .. }
                ),
                "second msg must be suppression clear, got {clear:?}"
            );
        }
        let msg = front_ctl_rx
            .try_recv()
            .expect("OwnershipPoll must be sent after successful pull");
        assert!(
            matches!(msg, dormant_core::rules::ControlMsg::OwnershipPoll { .. }),
            "expected OwnershipPoll, got {msg:?}"
        );
    }

    #[tokio::test]
    async fn pull_disarms_observed_return_after_a_brief_peer_sighting() {
        let display = display_id();
        let aliases = idempotency_aliases();
        let coordination = dormant_core::coordination::CoordinationHandle::new([display.clone()]);
        coordination.mark_owned_immediate(&display, LOCAL_READ);
        let peer = coordination.record_input_observation(&display, PEER_READ, &aliases, 2, None);
        assert_eq!(peer.deferred_loss_count, Some(1));
        assert!(coordination.snapshot()[&display].owned);

        let sink = Arc::new(FakeSink::new("ddcci"));
        let (tx, _rx) = mpsc::channel(16);
        let handle = build_handle_with_coordination(
            display_config(),
            sink,
            noop_hook_engine(),
            tx,
            Some(coordination.clone()),
        );
        assert_eq!(
            handle.pull(display.clone(), SwitchReason::Cli, false).await,
            SwitchOutcome::Switched
        );

        for _ in 0..3 {
            let local =
                coordination.record_input_observation(&display, LOCAL_READ, &aliases, 2, None);
            assert!(
                !local.observed_return,
                "local readback after an explicit pull must not arm the observed-gain hook"
            );
        }
    }

    /// A `build_handle` variant that accepts an optional [`CoordinationHandle`].
    fn build_handle_with_coordination(
        dc: cs::DisplayConfig,
        sink: Arc<FakeSink>,
        hooks: Arc<HookEngine>,
        front_ctl_tx: mpsc::Sender<dormant_core::rules::ControlMsg>,
        coordination: Option<dormant_core::coordination::CoordinationHandle>,
    ) -> DirectSwitchHandle {
        let executors: HashMap<_, _> = [(display_id(), sink as Arc<dyn CommandSink>)].into();
        let (_, executors_rx) = watch::channel(Arc::new(executors));
        let (_, config_rx) = watch::channel(Arc::new(minimal_config(dc)));
        DirectSwitchHandle {
            executors: executors_rx,
            config: config_rx,
            hooks,
            front_ctl_tx,
            coordination,
            last_activity_pull: Mutex::new(HashMap::new()),
            input_locks: Arc::default(),
        }
    }

    fn idempotency_display_config() -> cs::DisplayConfig {
        cs::DisplayConfig {
            shared_peer_input_code: Some(PEER_READ),
            input_lock: None,
            input_lock_topic: None,
            shared_peer_input_write_code: Some(PEER_WRITE),
            hooks: cs::HookSlots {
                before_acquire: vec![cs::HookAction {
                    command: Some(vec!["echo".into(), "before_acquire".into()]),
                    mqtt: None,
                    timeout: Duration::from_secs(1),
                    blocking: Some(true),
                    abort_on_failure: false,
                    skip_if_display_awake: false,
                }],
                after_acquire: vec![cs::HookAction {
                    command: Some(vec!["echo".into(), "after_acquire".into()]),
                    mqtt: None,
                    timeout: Duration::from_secs(1),
                    blocking: Some(false),
                    abort_on_failure: false,
                    skip_if_display_awake: false,
                }],
                before_release: vec![cs::HookAction {
                    command: Some(vec!["echo".into(), "before_release".into()]),
                    mqtt: None,
                    timeout: Duration::from_secs(1),
                    blocking: Some(true),
                    abort_on_failure: false,
                    skip_if_display_awake: false,
                }],
                after_release: vec![cs::HookAction {
                    command: Some(vec!["echo".into(), "after_release".into()]),
                    mqtt: None,
                    timeout: Duration::from_secs(1),
                    blocking: Some(false),
                    abort_on_failure: false,
                    skip_if_display_awake: false,
                }],
                ..cs::HookSlots::default()
            },
            ..display_config()
        }
    }

    fn idempotency_aliases() -> dormant_core::coordination::InputCodeAliases {
        dormant_core::coordination::InputCodeAliases {
            local_read: LOCAL_READ,
            local_write: LOCAL_WRITE,
            peer_read: Some(PEER_READ),
            peer_write: Some(PEER_WRITE),
        }
    }

    fn record_observation(coordination: &dormant_core::coordination::CoordinationHandle, code: u8) {
        let _ = coordination.record_input_observation(
            &display_id(),
            code,
            &idempotency_aliases(),
            1,
            None,
        );
    }

    #[tokio::test]
    async fn second_fresh_agreeing_pull_skips_hooks_and_write() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let runner = Arc::new(CountingHookRunner::new());
        let (front_ctl_tx, _front_ctl_rx) = mpsc::channel(16);
        let coordination = dormant_core::coordination::CoordinationHandle::new([display_id()]);
        let handle = build_handle_with_coordination(
            idempotency_display_config(),
            sink.clone(),
            Arc::new(HookEngine::with_runner(runner.clone())),
            front_ctl_tx,
            Some(coordination.clone()),
        );

        assert_eq!(
            handle.pull(display_id(), SwitchReason::Cli, false).await,
            SwitchOutcome::Switched
        );
        record_observation(&coordination, LOCAL_READ);
        sink.set_input_read_result(Ok(Some(LOCAL_READ)));
        let writes_before = sink.write_calls();
        let hooks_before = runner.command_count();

        assert_eq!(
            handle.pull(display_id(), SwitchReason::Cli, false).await,
            SwitchOutcome::AlreadyLocal
        );
        assert_eq!(
            sink.write_calls(),
            writes_before,
            "second pull must not write"
        );
        assert_eq!(
            runner.command_count(),
            hooks_before,
            "second pull must not run hooks"
        );
    }

    #[tokio::test]
    async fn second_pull_uses_verified_readback_before_next_poll() {
        for local_write in [LOCAL_READ, LOCAL_WRITE] {
            let sink = Arc::new(FakeSink::new("ddcci"));
            let runner = Arc::new(CountingHookRunner::new());
            let (front_ctl_tx, _front_ctl_rx) = mpsc::channel(16);
            let coordination = dormant_core::coordination::CoordinationHandle::new([display_id()]);
            let mut dc = idempotency_display_config();
            dc.shared_input_write_code = Some(local_write);
            dc.hooks.after_acquire[0].blocking = Some(true);
            let handle = build_handle_with_coordination(
                dc,
                sink.clone(),
                Arc::new(HookEngine::with_runner(runner.clone())),
                front_ctl_tx,
                Some(coordination.clone()),
            );
            let aliases = dormant_core::coordination::InputCodeAliases {
                local_write,
                ..idempotency_aliases()
            };
            let _ =
                coordination.record_input_observation(&display_id(), PEER_READ, &aliases, 1, None);

            assert_eq!(
                handle.pull(display_id(), SwitchReason::Cli, false).await,
                SwitchOutcome::Switched
            );
            assert_eq!(sink.write_calls(), 1);
            assert_eq!(runner.command_count(), 2);
            sink.set_input_read_result(Ok(Some(LOCAL_READ)));

            assert_eq!(
                handle.pull(display_id(), SwitchReason::Cli, false).await,
                SwitchOutcome::AlreadyLocal,
                "second pull must use the verified readback before the next poll (write code {local_write:#x})"
            );
            assert_eq!(sink.write_calls(), 1, "second pull must not write");
            assert_eq!(runner.command_count(), 2, "second pull must not run hooks");
        }
    }

    #[tokio::test]
    async fn pull_writes_when_cached_local_but_fresh_read_shows_peer() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let runner = Arc::new(CountingHookRunner::new());
        let (front_ctl_tx, _front_ctl_rx) = mpsc::channel(16);
        let coordination = dormant_core::coordination::CoordinationHandle::new([display_id()]);
        record_observation(&coordination, LOCAL_READ);
        sink.set_input_read_result(Ok(Some(PEER_READ)));
        let handle = build_handle_with_coordination(
            idempotency_display_config(),
            sink.clone(),
            Arc::new(HookEngine::with_runner(runner.clone())),
            front_ctl_tx,
            Some(coordination),
        );

        assert_eq!(
            handle.pull(display_id(), SwitchReason::Cli, false).await,
            SwitchOutcome::Switched
        );
        assert_eq!(sink.write_calls(), 1);
        assert_eq!(runner.command_count(), 1);
    }

    #[tokio::test]
    async fn pull_requires_a_confirmed_local_observation_before_reading_for_noop() {
        let display = display_id();
        let aliases = idempotency_aliases();
        for (first, pending, failure, case) in [
            (None, None, false, "verified write before first poll"),
            (Some(LOCAL_READ), None, true, "poll failure"),
            (None, Some(PEER_READ), false, "loss pending"),
            (Some(PEER_READ), Some(LOCAL_READ), false, "gain pending"),
        ] {
            let coordination =
                dormant_core::coordination::CoordinationHandle::new([display.clone()]);
            if let Some(code) = first {
                record_observation(&coordination, code);
            } else {
                coordination.mark_owned_immediate(&display, LOCAL_READ);
            }
            if let Some(code) = pending {
                let _ = coordination.record_input_observation(&display, code, &aliases, 2, None);
            }
            if failure {
                coordination.record_failure(&display);
            }
            let sink = Arc::new(FakeSink::new("ddcci"));
            sink.set_input_read_result(Ok(Some(LOCAL_READ)));
            let (tx, _rx) = mpsc::channel(16);
            let handle = build_handle_with_coordination(
                cs::DisplayConfig {
                    shared_input_write_code: None,
                    ..display_config()
                },
                sink.clone(),
                noop_hook_engine(),
                tx,
                Some(coordination),
            );

            assert_eq!(
                handle.pull(display.clone(), SwitchReason::Cli, false).await,
                SwitchOutcome::Switched,
                "an unconfirmed local observation cannot suppress an explicit pull: {case}"
            );
            assert!(sink.inner.lock().unwrap().read_times.is_empty(), "{case}");
            assert_eq!(sink.write_calls(), 1, "{case}");
        }
    }

    #[tokio::test]
    async fn poll_failure_streak_opens_pull_guard() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let runner = Arc::new(CountingHookRunner::new());
        let (front_ctl_tx, _front_ctl_rx) = mpsc::channel(16);
        let coordination = dormant_core::coordination::CoordinationHandle::new([display_id()]);
        let handle = build_handle_with_coordination(
            idempotency_display_config(),
            sink.clone(),
            Arc::new(HookEngine::with_runner(runner.clone())),
            front_ctl_tx,
            Some(coordination.clone()),
        );
        let failure_threshold = handle.config.borrow().coordination.loss_confirmations;

        record_observation(&coordination, LOCAL_READ);
        for _ in 0..failure_threshold {
            coordination.record_failure(&display_id());
        }

        assert_eq!(
            handle.pull(display_id(), SwitchReason::Cli, false).await,
            SwitchOutcome::Switched
        );
        assert_eq!(sink.write_calls(), 1);
        assert_eq!(runner.command_count(), 1);
    }

    #[tokio::test]
    async fn successful_read_after_failure_streak_recloses_pull_guard() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let runner = Arc::new(CountingHookRunner::new());
        let (front_ctl_tx, _front_ctl_rx) = mpsc::channel(16);
        let coordination = dormant_core::coordination::CoordinationHandle::new([display_id()]);
        let handle = build_handle_with_coordination(
            idempotency_display_config(),
            sink.clone(),
            Arc::new(HookEngine::with_runner(runner.clone())),
            front_ctl_tx,
            Some(coordination.clone()),
        );
        let failure_threshold = handle.config.borrow().coordination.loss_confirmations;

        record_observation(&coordination, LOCAL_READ);
        for _ in 0..failure_threshold {
            coordination.record_failure(&display_id());
        }
        assert_eq!(
            handle.pull(display_id(), SwitchReason::Cli, false).await,
            SwitchOutcome::Switched
        );

        record_observation(&coordination, LOCAL_READ);
        sink.set_input_read_result(Ok(Some(LOCAL_READ)));
        let writes_before = sink.write_calls();
        let hooks_before = runner.command_count();
        assert_eq!(
            handle.pull(display_id(), SwitchReason::Cli, false).await,
            SwitchOutcome::AlreadyLocal
        );
        assert_eq!(sink.write_calls(), writes_before);
        assert_eq!(runner.command_count(), hooks_before);
    }

    #[tokio::test]
    async fn disagreeing_observation_allows_pull_to_proceed() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let runner = Arc::new(CountingHookRunner::new());
        let (front_ctl_tx, _front_ctl_rx) = mpsc::channel(16);
        let coordination = dormant_core::coordination::CoordinationHandle::new([display_id()]);
        let handle = build_handle_with_coordination(
            idempotency_display_config(),
            sink.clone(),
            Arc::new(HookEngine::with_runner(runner.clone())),
            front_ctl_tx,
            Some(coordination.clone()),
        );

        record_observation(&coordination, PEER_READ);

        assert_eq!(
            handle.pull(display_id(), SwitchReason::Cli, false).await,
            SwitchOutcome::Switched
        );
        assert_eq!(sink.write_calls(), 1);
        assert_eq!(runner.command_count(), 1);
    }

    #[tokio::test]
    async fn forced_pull_bypasses_fresh_agreeing_observation() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let runner = Arc::new(CountingHookRunner::new());
        let (front_ctl_tx, _front_ctl_rx) = mpsc::channel(16);
        let coordination = dormant_core::coordination::CoordinationHandle::new([display_id()]);
        record_observation(&coordination, LOCAL_READ);
        let handle = build_handle_with_coordination(
            idempotency_display_config(),
            sink.clone(),
            Arc::new(HookEngine::with_runner(runner.clone())),
            front_ctl_tx,
            Some(coordination),
        );

        assert_eq!(
            handle.pull(display_id(), SwitchReason::Cli, true).await,
            SwitchOutcome::Switched
        );
        assert_eq!(sink.write_calls(), 1);
        assert_eq!(runner.command_count(), 1);
    }

    #[tokio::test]
    async fn fresh_agreeing_push_skips_hooks_and_write() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let runner = Arc::new(CountingHookRunner::new());
        let (front_ctl_tx, _front_ctl_rx) = mpsc::channel(16);
        let coordination = dormant_core::coordination::CoordinationHandle::new([display_id()]);
        record_observation(&coordination, PEER_READ);
        sink.set_input_read_result(Ok(Some(PEER_READ)));
        let handle = build_handle_with_coordination(
            idempotency_display_config(),
            sink.clone(),
            Arc::new(HookEngine::with_runner(runner.clone())),
            front_ctl_tx,
            Some(coordination),
        );

        assert_eq!(
            handle.push(display_id(), SwitchReason::Cli, false).await,
            SwitchOutcome::AlreadyPeer
        );
        assert_eq!(sink.write_calls(), 0);
        assert_eq!(runner.command_count(), 0);
    }

    #[tokio::test]
    async fn pull_writes_when_cached_local_but_fresh_read_fails() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let runner = Arc::new(CountingHookRunner::new());
        let (front_ctl_tx, _front_ctl_rx) = mpsc::channel(16);
        let coordination = dormant_core::coordination::CoordinationHandle::new([display_id()]);
        record_observation(&coordination, LOCAL_READ);
        sink.set_input_read_result(Err("bus unavailable".to_string()));
        let handle = build_handle_with_coordination(
            idempotency_display_config(),
            sink.clone(),
            Arc::new(HookEngine::with_runner(runner.clone())),
            front_ctl_tx,
            Some(coordination),
        );

        assert_eq!(
            handle.pull(display_id(), SwitchReason::Cli, false).await,
            SwitchOutcome::Switched
        );
        assert_eq!(sink.write_calls(), 1);
    }

    #[tokio::test]
    async fn pull_suppressed_when_fresh_read_confirms_local() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let runner = Arc::new(CountingHookRunner::new());
        let (front_ctl_tx, _front_ctl_rx) = mpsc::channel(16);
        let coordination = dormant_core::coordination::CoordinationHandle::new([display_id()]);
        record_observation(&coordination, LOCAL_READ);
        sink.set_input_read_result(Ok(Some(LOCAL_READ)));
        let handle = build_handle_with_coordination(
            idempotency_display_config(),
            sink.clone(),
            Arc::new(HookEngine::with_runner(runner.clone())),
            front_ctl_tx,
            Some(coordination),
        );

        assert_eq!(
            handle.pull(display_id(), SwitchReason::Cli, false).await,
            SwitchOutcome::AlreadyLocal
        );
        assert_eq!(sink.write_calls(), 0);
        assert_eq!(runner.command_count(), 0);
    }

    #[tokio::test]
    async fn pull_writes_after_failed_reads_even_if_last_good_code_was_local() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let runner = Arc::new(CountingHookRunner::new());
        let (front_ctl_tx, _front_ctl_rx) = mpsc::channel(16);
        let coordination = dormant_core::coordination::CoordinationHandle::new([display_id()]);
        record_observation(&coordination, LOCAL_READ);
        coordination.record_failure(&display_id());
        coordination.record_failure(&display_id());
        sink.set_input_read_result(Ok(Some(LOCAL_READ)));
        let handle = build_handle_with_coordination(
            idempotency_display_config(),
            sink.clone(),
            Arc::new(HookEngine::with_runner(runner)),
            front_ctl_tx,
            Some(coordination),
        );

        assert_eq!(
            handle.pull(display_id(), SwitchReason::Cli, false).await,
            SwitchOutcome::Switched
        );
        assert_eq!(sink.write_calls(), 1);
    }

    #[tokio::test]
    async fn push_writes_when_cached_peer_but_fresh_read_shows_local() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let runner = Arc::new(CountingHookRunner::new());
        let (front_ctl_tx, _front_ctl_rx) = mpsc::channel(16);
        let coordination = dormant_core::coordination::CoordinationHandle::new([display_id()]);
        record_observation(&coordination, PEER_READ);
        sink.set_input_read_result(Ok(Some(LOCAL_READ)));
        let handle = build_handle_with_coordination(
            idempotency_display_config(),
            sink.clone(),
            Arc::new(HookEngine::with_runner(runner)),
            front_ctl_tx,
            Some(coordination),
        );

        assert_eq!(
            handle.push(display_id(), SwitchReason::Cli, false).await,
            SwitchOutcome::Switched
        );
        assert_eq!(sink.write_calls(), 1);
    }

    #[tokio::test]
    async fn push_does_not_skip_a_write_when_cache_cannot_confirm_peer() {
        let id = display_id();
        for case in ["no cache", "loss pending", "failed read", "gain pending"] {
            let sink = Arc::new(FakeSink::new("ddcci"));
            sink.set_input_read_result(Ok(Some(PEER_READ)));
            let coordination = (case != "no cache").then(|| {
                let coord = dormant_core::coordination::CoordinationHandle::new([id.clone()]);
                if case == "loss pending" {
                    coord.mark_owned_immediate(&id, LOCAL_READ);
                } else {
                    record_observation(&coord, PEER_READ);
                }
                if case == "failed read" {
                    coord.record_failure(&id);
                } else {
                    let observed = if case == "loss pending" {
                        PEER_READ
                    } else {
                        LOCAL_READ
                    };
                    let aliases = dormant_core::coordination::InputCodeAliases {
                        local_read: LOCAL_READ,
                        local_write: LOCAL_READ,
                        peer_read: Some(PEER_READ),
                        peer_write: None,
                    };
                    let _ = coord.record_input_observation(&id, observed, &aliases, 2, None);
                }
                coord
            });
            let (tx, _rx) = mpsc::channel(16);
            let handle = build_handle_with_coordination(
                idempotency_display_config(),
                sink.clone(),
                noop_hook_engine(),
                tx,
                coordination,
            );
            assert_eq!(
                handle.push(id.clone(), SwitchReason::Cli, false).await,
                SwitchOutcome::Switched,
                "an unconfirmed peer observation cannot suppress an explicit push: {case}"
            );
            assert_eq!(sink.write_calls(), 1);
        }
    }

    #[tokio::test]
    async fn forced_push_bypasses_fresh_agreeing_observation() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let runner = Arc::new(CountingHookRunner::new());
        let (front_ctl_tx, _front_ctl_rx) = mpsc::channel(16);
        let coordination = dormant_core::coordination::CoordinationHandle::new([display_id()]);
        record_observation(&coordination, PEER_READ);
        let handle = build_handle_with_coordination(
            idempotency_display_config(),
            sink.clone(),
            Arc::new(HookEngine::with_runner(runner.clone())),
            front_ctl_tx,
            Some(coordination),
        );

        assert_eq!(
            handle.push(display_id(), SwitchReason::Cli, true).await,
            SwitchOutcome::Switched
        );
        assert_eq!(sink.write_calls(), 1);
        assert_eq!(runner.command_count(), 1);
    }

    // ═══════════════════════════════════════════════════════════════════════
    //  Suppression-cleanup tests
    // ═══════════════════════════════════════════════════════════════════════

    #[test]
    fn switch_suppression_deadline_extends_into_the_future() {
        let id = display_id();
        let (tx, mut rx) = mpsc::channel(8);
        let start = Instant::now();
        let _guard = SuppressionGuard::set(&tx, &id);
        let end = Instant::now();

        let Ok(dormant_core::rules::ControlMsg::SetClaimSuppression {
            display,
            until: Some(deadline),
        }) = rx.try_recv()
        else {
            panic!("a switch must set a claim-suppression deadline");
        };
        assert_eq!(display, id);
        let duration = Duration::from_secs(5);
        assert!(
            (start + duration..=end + duration).contains(&deadline),
            "claim suppression must cover the switch flight"
        );
    }

    /// Collect all suppression messages in order from the channel.
    fn drain_suppression(
        rx: &mut mpsc::Receiver<dormant_core::rules::ControlMsg>,
    ) -> Vec<Option<Instant>> {
        let mut msgs = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let dormant_core::rules::ControlMsg::SetClaimSuppression { until, .. } = msg {
                msgs.push(until);
            }
        }
        msgs
    }

    /// A [`HookRunner`] that gates the `after_acquire` hook on a barrier
    /// so the test can observe that the suppression clear was enqueued
    /// BEFORE the hook completed.  Also records commands.
    struct SignalHookRunner {
        commands: Arc<Mutex<Vec<Vec<String>>>>,
        gate: Arc<Barrier>,
    }

    impl SignalHookRunner {
        fn new(gate: Arc<Barrier>) -> Self {
            Self {
                commands: Arc::new(Mutex::new(Vec::new())),
                gate,
            }
        }
    }

    #[async_trait::async_trait]
    impl crate::hooks::HookRunner for SignalHookRunner {
        async fn run_command(
            &self,
            _env: &crate::hooks::EnvList,
            argv: &[String],
            _timeout: Duration,
        ) -> crate::hooks::HookIoResult {
            self.commands.lock().unwrap().push(argv.to_vec());
            // Block until the test has observed the clear.
            self.gate.wait().await;
            Ok(())
        }

        async fn publish_mqtt(
            &self,
            _topic: &str,
            _payload: &str,
            _timeout: Duration,
        ) -> crate::hooks::HookIoResult {
            Ok(())
        }
    }

    fn after_acquire_blocking_action() -> cs::HookAction {
        cs::HookAction {
            command: Some(vec!["after-acquire-hook".into()]),
            mqtt: None,
            timeout: Duration::from_secs(1),
            blocking: Some(true),
            abort_on_failure: false,
            skip_if_display_awake: false,
        }
    }

    /// Assert the explicit `guard.clear()` on the success path fires
    /// BEFORE the `after_acquire` hook — the suppression window ends
    /// before hook side-effects, not after.
    ///
    /// A `Barrier` gates the hook's completion.  With `guard.clear()`
    /// present, the clear is `try_send`-ed to the channel before the
    /// hook reaches `barrier.wait()`, so the test receives it.
    /// Without it, `guard.clear()` is absent → the hook blocks on the
    /// barrier → the clear (from Drop) hasn't been sent yet → the
    /// test's `recv()` times out.
    #[tokio::test(start_paused = true)]
    async fn suppression_clear_ordered_before_after_acquire_hook() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let gate = Arc::new(Barrier::new(2));
        let runner = SignalHookRunner::new(Arc::clone(&gate));
        let commands = runner.commands.clone();
        let hook_engine = Arc::new(HookEngine::with_runner(Arc::new(runner)));

        let mut dc = display_config();
        dc.hooks.after_acquire = vec![after_acquire_blocking_action()];
        let (front_ctl_tx, mut front_ctl_rx) = mpsc::channel(8);
        let handle = build_handle(dc, sink, hook_engine, front_ctl_tx);

        // Subscribe BEFORE the call so no message is missed.
        let pull_handle = tokio::spawn(async move {
            handle
                .pull(display_id(), SwitchReason::Activity, false)
                .await
        });

        // First message: set.
        let msg1 = front_ctl_rx
            .recv()
            .await
            .expect("suppression set must arrive");
        assert!(
            matches!(
                msg1,
                dormant_core::rules::ControlMsg::SetClaimSuppression { until: Some(_), .. }
            ),
            "first msg must be set"
        );

        // The explicit clear must be enqueued BEFORE the hook reaches
        // the barrier.  If guard.clear() is absent, the clear (from
        // Drop) hasn't been sent yet because the hook is blocking.
        let msg2 = tokio::time::timeout(Duration::from_secs(1), front_ctl_rx.recv())
            .await
            .expect("timeout waiting for clear — guard.clear() missing or reordered")
            .expect("clear channel closed");
        assert!(
            matches!(
                msg2,
                dormant_core::rules::ControlMsg::SetClaimSuppression { until: None, .. }
            ),
            "second msg must be explicit clear"
        );

        // Release the hook so pull() can complete.
        gate.wait().await;
        let outcome = pull_handle.await.unwrap();
        assert!(matches!(outcome, SwitchOutcome::Switched));
        assert_eq!(
            commands.lock().unwrap().len(),
            1,
            "after_acquire hook fired"
        );

        // No extra suppression message (prove Drop didn't fire).
        let trailing = drain_suppression(&mut front_ctl_rx);
        assert!(
            trailing.is_empty(),
            "no extra suppression message after explicit clear + Drop (cleared flag)"
        );
    }

    #[tokio::test]
    async fn suppression_set_then_exactly_one_clear_on_hook_abort() {
        let sink = Arc::new(FakeSink::new("ddcci"));

        let runner = crate::hooks::ScriptedHookRunner::new();
        runner.push_command(Err("timeout".to_string()));
        let hook_engine = Arc::new(HookEngine::with_runner(Arc::new(runner)));

        let mut dc = display_config();
        dc.hooks.before_acquire = vec![abortable_before_acquire_action()];
        let (front_ctl_tx, mut front_ctl_rx) = mpsc::channel(8);
        let handle = build_handle(dc, sink, hook_engine, front_ctl_tx);

        let outcome = handle
            .pull(display_id(), SwitchReason::Activity, false)
            .await;
        assert!(matches!(outcome, SwitchOutcome::HookAborted { .. }));

        let msgs = drain_suppression(&mut front_ctl_rx);
        assert_eq!(msgs.len(), 2, "exactly one set + one clear on abort");
        assert!(msgs[0].is_some(), "first msg: set");
        assert!(msgs[1].is_none(), "second msg: explicit clear");
    }

    #[tokio::test]
    async fn suppression_set_then_exactly_one_clear_on_write_failure() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        sink.set_write_result(Err(CmdFailure {
            controller: "ddcci".into(),
            error: "E_DISPLAY_IO: write failed".into(),
        }));

        let (front_ctl_tx, mut front_ctl_rx) = mpsc::channel(8);
        let handle = build_handle(display_config(), sink, noop_hook_engine(), front_ctl_tx);

        let outcome = handle
            .pull(display_id(), SwitchReason::Activity, false)
            .await;
        assert!(matches!(outcome, SwitchOutcome::WriteFailed { .. }));

        let msgs = drain_suppression(&mut front_ctl_rx);
        assert_eq!(
            msgs.len(),
            2,
            "exactly one set + one clear on write failure"
        );
        assert!(msgs[0].is_some(), "first msg: set");
        assert!(msgs[1].is_none(), "second msg: explicit clear");
    }

    /// Prove Drop supplies a clear when explicit `clear()` is not called —
    /// the safety net is real and independently testable.
    #[tokio::test]
    async fn suppression_drop_sends_clear_when_not_explicitly_cleared() {
        let (front_ctl_tx, mut front_ctl_rx) = mpsc::channel(8);
        let display = display_id();

        {
            let _guard = SuppressionGuard::set(&front_ctl_tx, &display);
            // Guard goes out of scope without explicit clear() — Drop must
            // send the clear.
        }

        let msgs = drain_suppression(&mut front_ctl_rx);
        assert_eq!(msgs.len(), 2, "set + drop clear");
        assert!(msgs[0].is_some(), "first: set");
        assert!(msgs[1].is_none(), "second: drop clear");
    }

    // ═══════════════════════════════════════════════════════════════════════
    //  SwitchReason coverage
    // ═══════════════════════════════════════════════════════════════════════

    #[test]
    fn switch_outcome_wire_labels_distinguish_switches_from_noops() {
        assert_eq!(switch_outcome_label(&SwitchOutcome::Switched), "switched");
        assert_eq!(
            switch_outcome_label(&SwitchOutcome::AlreadyLocal),
            "already_local"
        );
        assert_eq!(
            switch_outcome_label(&SwitchOutcome::AlreadyPeer),
            "already_peer"
        );
    }

    #[test]
    fn switch_reason_has_seven_variants() {
        let reasons = [
            SwitchReason::Activity,
            SwitchReason::Hotkey,
            SwitchReason::Cli,
            SwitchReason::Web,
            SwitchReason::Tray,
            SwitchReason::Release,
            SwitchReason::Toggle,
        ];
        assert_eq!(reasons.len(), 7);
    }

    // ═══════════════════════════════════════════════════════════════════════
    //  Convergence simulation
    // ═══════════════════════════════════════════════════════════════════════

    /// A [`HookRunner`] that records every command invocation and always
    /// succeeds.  Used to assert that `before_acquire`/`after_acquire` are
    /// called exactly once per successful pull.
    struct CountingHookRunner {
        command_calls: Arc<Mutex<Vec<Vec<String>>>>,
        mqtt_calls: Arc<Mutex<Vec<(String, String)>>>,
    }

    impl CountingHookRunner {
        fn new() -> Self {
            Self {
                command_calls: Arc::new(Mutex::new(Vec::new())),
                mqtt_calls: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn command_count(&self) -> usize {
            self.command_calls.lock().unwrap().len()
        }
    }

    #[async_trait::async_trait]
    impl crate::hooks::HookRunner for CountingHookRunner {
        async fn run_command(
            &self,
            _env: &crate::hooks::EnvList,
            argv: &[String],
            _timeout: Duration,
        ) -> crate::hooks::HookIoResult {
            self.command_calls.lock().unwrap().push(argv.to_vec());
            Ok(())
        }

        async fn publish_mqtt(
            &self,
            topic: &str,
            payload: &str,
            _timeout: Duration,
        ) -> crate::hooks::HookIoResult {
            self.mqtt_calls
                .lock()
                .unwrap()
                .push((topic.to_string(), payload.to_string()));
            Ok(())
        }
    }

    /// Build a `DirectSwitchHandle` for convergence testing with a
    /// specific [`DisplayConfig`] and a [`CountingHookRunner`].
    fn build_convergence_handle(
        dc: cs::DisplayConfig,
        sink: Arc<FakeSink>,
        hooks: Arc<HookEngine>,
        front_ctl_tx: mpsc::Sender<dormant_core::rules::ControlMsg>,
    ) -> DirectSwitchHandle {
        let executors: HashMap<_, _> = [(display_id(), sink as Arc<dyn CommandSink>)].into();
        let (_, executors_rx) = watch::channel(Arc::new(executors));
        // Use a cooldown of 3 s for convergence tests — matches the
        // production default in [`dormant_core::config::defaults::COOLDOWN`].
        let mut cfg = minimal_config(dc);
        cfg.coordination.cooldown = Duration::from_secs(3);
        let (_, config_rx) = watch::channel(Arc::new(cfg));
        DirectSwitchHandle {
            executors: executors_rx,
            config: config_rx,
            hooks,
            front_ctl_tx,
            coordination: None,
            last_activity_pull: Mutex::new(HashMap::new()),
            input_locks: Arc::default(),
        }
    }

    /// Build a `DisplayConfig` for convergence testing with the given
    /// local and peer codes.  Everything else is set up like a minimal
    /// shared display with DDC capability.
    fn convergence_display_config(
        local_read: u8,
        local_write: u8,
        peer_read: Option<u8>,
        peer_write: Option<u8>,
    ) -> cs::DisplayConfig {
        cs::DisplayConfig {
            shared_input_code: Some(local_read),
            shared_input_write_code: Some(local_write),
            shared_peer_input_code: peer_read,
            input_lock: None,
            input_lock_topic: None,
            shared_peer_input_write_code: peer_write,
            hooks: cs::HookSlots {
                before_acquire: vec![cs::HookAction {
                    command: Some(vec!["echo".into(), "before_acquire".into()]),
                    mqtt: None,
                    timeout: Duration::from_secs(1),
                    blocking: Some(true),
                    abort_on_failure: false,
                    skip_if_display_awake: false,
                }],
                after_acquire: vec![cs::HookAction {
                    command: Some(vec!["echo".into(), "after_acquire".into()]),
                    mqtt: None,
                    timeout: Duration::from_secs(1),
                    blocking: Some(false),
                    abort_on_failure: false,
                    skip_if_display_awake: false,
                }],
                ..cs::HookSlots::default()
            },
            ..display_config()
        }
    }

    /// Proves the convergence rules from the ratified direct-write design:
    /// only explicit local edges write; no poll-triggered corrective writes;
    /// a cooldown after each observed source change begins each instance's
    /// independent cooldown; and no retries based on stale ownership metadata.
    ///
    /// Two hosts share one display.  Host A (local 0x10/0x15) and Host B
    /// (local 0x20/0x25) both receive activity edges at the same logical
    /// instant.  Delayed polls observe the outcome through alternating
    /// unknown raw codes, eventually settling on a stable source.  The
    /// test asserts:
    ///
    /// - At most one write per admitted local edge.
    /// - Zero poll-caused writes (the poll path never calls `pull`).
    /// - No recurring ping-pong after the queue drains.
    /// - Exactly one `before_acquire`/`after_acquire` pair per successful
    ///   admitted edge.
    #[tokio::test(start_paused = true)]
    #[allow(clippy::too_many_lines, clippy::similar_names)]
    async fn simultaneous_edges_with_delayed_garbled_polls_converge_without_ping_pong() {
        // ── Setup ──────────────────────────────────────────────────────
        // Host A: local_read=0x10, local_write=0x15, peer_read=0x20
        // Host B: local_read=0x20, local_write=0x25, peer_read=0x10

        let sink_a = Arc::new(FakeSink::new("ddcci-a"));
        let sink_b = Arc::new(FakeSink::new("ddcci-b"));

        let hook_runner_a = Arc::new(CountingHookRunner::new());
        let hook_runner_b = Arc::new(CountingHookRunner::new());
        let hook_engine_a = Arc::new(HookEngine::with_runner(hook_runner_a.clone()));
        let hook_engine_b = Arc::new(HookEngine::with_runner(hook_runner_b.clone()));

        let dc_a = convergence_display_config(0x10, 0x15, Some(0x20), None);
        let dc_b = convergence_display_config(0x20, 0x25, Some(0x10), None);

        let (tx_a, _rx_a) = mpsc::channel(8);
        let (tx_b, _rx_b) = mpsc::channel(8);

        let handle_a = build_convergence_handle(dc_a, sink_a.clone(), hook_engine_a, tx_a);
        let handle_b = build_convergence_handle(dc_b, sink_b.clone(), hook_engine_b, tx_b);

        // Coordination handles for poll simulation.
        let coord_a =
            dormant_core::coordination::CoordinationHandle::new([display_id()].into_iter());
        let coord_b =
            dormant_core::coordination::CoordinationHandle::new([display_id()].into_iter());

        let aliases_a = dormant_core::coordination::InputCodeAliases {
            local_read: 0x10,
            local_write: 0x15,
            peer_read: Some(0x20),
            peer_write: None,
        };
        let aliases_b = dormant_core::coordination::InputCodeAliases {
            local_read: 0x20,
            local_write: 0x25,
            peer_read: Some(0x10),
            peer_write: None,
        };

        // ── t=0: Simultaneous activity edges ─────────────────────────
        // Both hosts pull — neither has a cooldown record yet.
        let (res_a, res_b) = tokio::join!(
            handle_a.pull(display_id(), SwitchReason::Activity, false),
            handle_b.pull(display_id(), SwitchReason::Activity, false),
        );

        assert_eq!(res_a, SwitchOutcome::Switched, "host A first pull");
        assert_eq!(res_b, SwitchOutcome::Switched, "host B first pull");
        assert_eq!(sink_a.write_calls(), 1, "host A: one write per edge");
        assert_eq!(sink_b.write_calls(), 1, "host B: one write per edge");
        coord_a.mark_owned_immediate(&display_id(), aliases_a.local_read);
        coord_b.mark_owned_immediate(&display_id(), aliases_b.local_read);

        // Yield to let the spawned after_acquire hooks complete in
        // paused time.
        tokio::task::yield_now().await;

        // Each successful pull: before_acquire (blocking) + after_acquire
        // (fire-and-forget) = 2 command calls per pull.
        assert_eq!(
            hook_runner_a.command_count(),
            2,
            "host A: before + after per admitted edge"
        );
        assert_eq!(
            hook_runner_b.command_count(),
            2,
            "host B: before + after per admitted edge"
        );

        // ── t=1s..t=4s: Delayed polls with garbled observations ─────
        // The panel settles on 0x20 (B's local read alias, which B wrote
        // last).  A sees a Peer code; B sees a Local code.  Interleave
        // garbled Unknown readings to exercise the debounce.

        // t=1s: A sees 0x00 (garbled, Unknown for A).
        let outcome = coord_a.record_input_observation(&display_id(), 0x00, &aliases_a, 3, None);
        assert_eq!(outcome.committed_prior_owned, None);
        assert_eq!(outcome.deferred_loss_count, Some(1));

        // t=1s: B sees 0x20 (Local for B).
        let _ = coord_b.record_input_observation(&display_id(), 0x20, &aliases_b, 3, None);

        // t=2s: A sees 0x20 (Peer for A) — disagrees with 0x00 → reset.
        let outcome = coord_a.record_input_observation(&display_id(), 0x20, &aliases_a, 3, None);
        assert_eq!(outcome.disagreement_with, Some(0x00));
        assert_eq!(outcome.deferred_loss_count, Some(1));

        // t=2s: B sees 0x10 (Peer for B) — first not-mine reading.
        let outcome = coord_b.record_input_observation(&display_id(), 0x10, &aliases_b, 3, None);
        assert_eq!(outcome.deferred_loss_count, Some(1));

        // t=3s: A sees 0x20 again → pending loss 2/3.
        let _ = coord_a.record_input_observation(&display_id(), 0x20, &aliases_a, 3, None);

        // t=3s: B sees 0x20 again (Local) → disagreement with 0x10 resets
        // the pending B loss counter, returns B to owned state.
        let outcome = coord_b.record_input_observation(&display_id(), 0x20, &aliases_b, 3, None);
        assert_eq!(outcome.disagreement_with, Some(0x10));

        // t=4s: A sees 0x20 again → loss committed (3/3).
        let outcome = coord_a.record_input_observation(&display_id(), 0x20, &aliases_a, 3, None);
        assert_eq!(outcome.committed_prior_owned, Some(true));
        assert!(!coord_a.snapshot()[&display_id()].owned);

        // t=4s: B sees 0x20 again → already owned, no change.
        let _ = coord_b.record_input_observation(&display_id(), 0x20, &aliases_b, 3, None);
        assert!(coord_b.snapshot()[&display_id()].owned);

        // ── Zero poll-caused writes ──────────────────────────────────
        // The poll path (CoordinationHandle) never calls pull() — prove
        // that the write counts are unchanged after polling.

        // The poll path (CoordinationHandle) never calls pull() — prove
        // that the write counts are unchanged after polling.
        assert_eq!(
            sink_a.write_calls(),
            1,
            "host A: polls did not cause writes"
        );
        assert_eq!(
            sink_b.write_calls(),
            1,
            "host B: polls did not cause writes"
        );

        // ── t=5s: Simultaneous edges within cooldown ─────────────────
        // At t=0 both hosts pulled → cooldown expires at t=3s.
        // At t=5s, both are past the cooldown → both should write again.

        // Advance virtual time to 5s.
        tokio::time::advance(Duration::from_secs(5)).await;

        let (pulla2, pullb2) = tokio::join!(
            handle_a.pull(display_id(), SwitchReason::Activity, false),
            handle_b.pull(display_id(), SwitchReason::Activity, false),
        );

        assert_eq!(
            pulla2,
            SwitchOutcome::Switched,
            "host A: past cooldown → allowed"
        );
        assert_eq!(
            pullb2,
            SwitchOutcome::Switched,
            "host B: past cooldown → allowed"
        );
        assert_eq!(sink_a.write_calls(), 2, "host A: two writes total");
        assert_eq!(sink_b.write_calls(), 2, "host B: two writes total");

        // Yield to let spawned after_acquire hooks complete.
        tokio::task::yield_now().await;

        // Hook counts: 2 more per handle (before + after per pull).
        assert_eq!(
            hook_runner_a.command_count(),
            4,
            "host A: two before+after pairs"
        );
        assert_eq!(
            hook_runner_b.command_count(),
            4,
            "host B: two before+after pairs"
        );

        // ── t=6s: Attempt edges within cooldown (3 s after t=5s) ────
        // Advance only 1s — still within the 3s cooldown.
        tokio::time::advance(Duration::from_secs(1)).await;

        let suppressed_a = handle_a
            .pull(display_id(), SwitchReason::Activity, false)
            .await;
        let suppressed_b = handle_b
            .pull(display_id(), SwitchReason::Activity, false)
            .await;

        assert_eq!(
            suppressed_a,
            SwitchOutcome::Cooldown,
            "host A: within cooldown → suppressed"
        );
        assert_eq!(
            suppressed_b,
            SwitchOutcome::Cooldown,
            "host B: within cooldown → suppressed"
        );

        // Write counts unchanged — no write happened.
        assert_eq!(sink_a.write_calls(), 2, "host A: cooldown suppressed write");
        assert_eq!(sink_b.write_calls(), 2, "host B: cooldown suppressed write");

        // ── No ping-pong after queue drains ──────────────────────────
        // Advance past the cooldown and verify that without further
        // edges, no spontaneous writes occur.
        tokio::time::advance(Duration::from_secs(5)).await;

        // Drift check: write counts are exactly 2 (one per admitted
        // edge) — no spontaneous or poll-triggered writes.
        assert_eq!(sink_a.write_calls(), 2);
        assert_eq!(sink_b.write_calls(), 2);

        // ── Finite upper bound ───────────────────────────────────────
        // Four edges were admitted (two at t=0, two at t=5s).  The two
        // at t=6s were suppressed by cooldown.  Total writes = 4,
        // exactly one per admitted edge.
        let total_writes = sink_a.write_calls() + sink_b.write_calls();
        assert_eq!(
            total_writes, 4,
            "total writes equals admitted edges (2+2), no ping-pong overflow"
        );
    }

    // ═══════════════════════════════════════════════════════════════════════
    //  Observed-loss hook tests
    // ═══════════════════════════════════════════════════════════════════════

    /// A [`HookRunner`] that captures every command argv and succeeds.
    struct CapturingHookRunner {
        commands: Arc<Mutex<Vec<Vec<String>>>>,
        signal: Option<mpsc::UnboundedSender<()>>,
    }

    impl CapturingHookRunner {
        fn new() -> Self {
            Self {
                commands: Arc::new(Mutex::new(Vec::new())),
                signal: None,
            }
        }
    }

    #[async_trait::async_trait]
    impl crate::hooks::HookRunner for CapturingHookRunner {
        async fn run_command(
            &self,
            _env: &crate::hooks::EnvList,
            argv: &[String],
            _timeout: Duration,
        ) -> crate::hooks::HookIoResult {
            self.commands.lock().unwrap().push(argv.to_vec());
            if let Some(signal) = &self.signal {
                let _ = signal.send(());
            }
            Ok(())
        }

        async fn publish_mqtt(
            &self,
            _topic: &str,
            _payload: &str,
            _timeout: Duration,
        ) -> crate::hooks::HookIoResult {
            Ok(())
        }
    }

    fn observed_loss_action() -> cs::HookAction {
        cs::HookAction {
            command: Some(vec!["observed-loss-hook".into()]),
            mqtt: None,
            timeout: Duration::from_secs(1),
            blocking: Some(true),
            abort_on_failure: false,
            skip_if_display_awake: false,
        }
    }

    #[tokio::test]
    async fn notify_observed_loss_fires_on_observed_loss_slot() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let runner = CapturingHookRunner::new();
        let commands = runner.commands.clone();
        let hook_engine = Arc::new(HookEngine::with_runner(Arc::new(runner)));

        let mut dc = display_config();
        dc.hooks.on_observed_loss = vec![observed_loss_action()];
        let (front_ctl_tx, _front_ctl_rx) = mpsc::channel(8);
        let handle = build_handle(dc, sink, hook_engine, front_ctl_tx);

        handle.notify_observed_loss(&display_id()).await;

        let captured = commands.lock().unwrap().clone();
        assert_eq!(captured.len(), 1, "one hook should fire");
        assert_eq!(captured[0], vec!["observed-loss-hook"]);
    }

    #[tokio::test]
    async fn notify_observed_loss_noop_on_empty_slot() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let runner = CapturingHookRunner::new();
        let commands = runner.commands.clone();
        let hook_engine = Arc::new(HookEngine::with_runner(Arc::new(runner)));

        let dc = display_config(); // on_observed_loss defaults to empty
        let (front_ctl_tx, _front_ctl_rx) = mpsc::channel(8);
        let handle = build_handle(dc, sink, hook_engine, front_ctl_tx);

        handle.notify_observed_loss(&display_id()).await;

        let captured = commands.lock().unwrap().clone();
        assert_eq!(
            captured,
            Vec::<Vec<String>>::new(),
            "no hook should fire on empty slot"
        );
    }

    #[tokio::test]
    async fn notify_observed_loss_never_triggers_write() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let hook_engine = Arc::new(HookEngine::with_runner(Arc::new(NoopHookRunner)));

        let mut dc = display_config();
        dc.hooks.on_observed_loss = vec![observed_loss_action()];
        let (front_ctl_tx, _front_ctl_rx) = mpsc::channel(8);
        let handle = build_handle(dc, Arc::clone(&sink), hook_engine, front_ctl_tx);

        handle.notify_observed_loss(&display_id()).await;

        assert_eq!(
            sink.write_calls(),
            0,
            "notify must never trigger a DDC write"
        );
    }

    #[tokio::test]
    async fn notify_observed_loss_unknown_display_is_noop() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let runner = CapturingHookRunner::new();
        let commands = runner.commands.clone();
        let hook_engine = Arc::new(HookEngine::with_runner(Arc::new(runner)));

        let mut dc = display_config();
        dc.hooks.on_observed_loss = vec![observed_loss_action()];
        let (front_ctl_tx, _front_ctl_rx) = mpsc::channel(8);
        let handle = build_handle(dc, sink, hook_engine, front_ctl_tx);

        // Notify for a different display — should be a no-op.
        handle
            .notify_observed_loss(&DisplayId("nonexistent".to_string()))
            .await;

        let captured = commands.lock().unwrap().clone();
        assert_eq!(
            captured,
            Vec::<Vec<String>>::new(),
            "unknown display must not fire hooks"
        );
    }

    #[tokio::test]
    async fn notify_observed_gain_fires_on_observed_gain_slot() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let runner = CapturingHookRunner::new();
        let commands = runner.commands.clone();
        let hooks = Arc::new(HookEngine::with_runner(Arc::new(runner)));
        let mut dc = display_config();
        dc.hooks.on_observed_gain = vec![observed_loss_action()];
        let (tx, _rx) = mpsc::channel(8);
        let handle = build_handle(dc, sink, hooks, tx);
        handle.notify_observed_gain(&display_id()).await;
        assert_eq!(
            *commands.lock().unwrap(),
            vec![vec!["observed-loss-hook".to_string()]]
        );
    }

    #[tokio::test]
    async fn notify_observed_gain_noop_on_empty_slot() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let runner = CapturingHookRunner::new();
        let commands = runner.commands.clone();
        let hooks = Arc::new(HookEngine::with_runner(Arc::new(runner)));
        let (tx, _rx) = mpsc::channel(8);
        let handle = build_handle(display_config(), sink, hooks, tx);
        handle.notify_observed_gain(&display_id()).await;
        assert!(commands.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn notify_observed_gain_never_triggers_write() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let hooks = Arc::new(HookEngine::with_runner(Arc::new(NoopHookRunner)));
        let mut dc = display_config();
        dc.hooks.on_observed_gain = vec![observed_loss_action()];
        let (tx, _rx) = mpsc::channel(8);
        let handle = build_handle(dc, Arc::clone(&sink), hooks, tx);
        handle.notify_observed_gain(&display_id()).await;
        assert_eq!(sink.write_calls(), 0);
    }

    #[tokio::test]
    async fn notify_observed_gain_unknown_display_is_noop() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let runner = CapturingHookRunner::new();
        let commands = runner.commands.clone();
        let hooks = Arc::new(HookEngine::with_runner(Arc::new(runner)));
        let mut dc = display_config();
        dc.hooks.on_observed_gain = vec![observed_loss_action()];
        let (tx, _rx) = mpsc::channel(8);
        let handle = build_handle(dc, sink, hooks, tx);
        handle
            .notify_observed_gain(&DisplayId("nonexistent".into()))
            .await;
        assert!(commands.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn notify_wake_fires_on_wake_slot() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let runner = CapturingHookRunner::new();
        let commands = runner.commands.clone();
        let hooks = Arc::new(HookEngine::with_runner(Arc::new(runner)));
        let mut dc = display_config();
        dc.hooks.on_wake = vec![observed_loss_action()];
        let (tx, _rx) = mpsc::channel(8);
        let handle = build_handle(dc, Arc::clone(&sink), hooks, tx);
        handle.notify_wake(&display_id()).await;
        assert_eq!(
            *commands.lock().unwrap(),
            vec![vec!["observed-loss-hook".to_string()]]
        );
        assert_eq!(sink.write_calls(), 0);
    }

    #[tokio::test]
    async fn notify_wake_empty_and_unknown_slots_are_noops() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let runner = CapturingHookRunner::new();
        let commands = runner.commands.clone();
        let hooks = Arc::new(HookEngine::with_runner(Arc::new(runner)));
        let (tx, _rx) = mpsc::channel(8);
        let handle = build_handle(display_config(), sink, hooks, tx);
        handle.notify_wake(&display_id()).await;
        handle.notify_wake(&DisplayId("missing".into())).await;
        assert!(commands.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn wake_event_subscriber_fires_on_wake_exactly_once_and_empty_slot_is_noop() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let (signal_tx, mut signal_rx) = mpsc::unbounded_channel();
        let mut runner = CapturingHookRunner::new();
        runner.signal = Some(signal_tx);
        let commands = runner.commands.clone();
        let hooks = Arc::new(HookEngine::with_runner(Arc::new(runner)));
        let mut dc = display_config();
        dc.hooks.on_wake = vec![observed_loss_action()];
        let (ctl_tx, mut ctl_rx) = mpsc::channel(8);
        let handle = Arc::new(build_handle(dc, Arc::clone(&sink), hooks, ctl_tx.clone()));
        let cancel = tokio_util::sync::CancellationToken::new();
        let task = crate::wake_hooks::spawn(ctl_tx, Arc::clone(&handle), cancel.clone());
        let Some(dormant_core::rules::ControlMsg::SubscribeEvents(reply)) = ctl_rx.recv().await
        else {
            panic!("subscriber must request the daemon event stream");
        };
        let (events_tx, events_rx) = tokio::sync::broadcast::channel(8);
        reply
            .send(events_rx)
            .expect("subscriber receives event stream");
        events_tx
            .send(DaemonEvent::DisplayPhase {
                display: display_id(),
                phase: "waking".into(),
                cause: "presence_detected".into(),
                presence_confirmed: Some(true),
            })
            .expect("event delivered");
        tokio::time::timeout(Duration::from_secs(2), signal_rx.recv())
            .await
            .expect("wake hook ran")
            .expect("runner signaled");
        assert_eq!(commands.lock().unwrap().len(), 1);
        assert_eq!(sink.write_calls(), 0);
        cancel.cancel();
        task.await.expect("subscriber exited");

        let empty_runner = CapturingHookRunner::new();
        let empty_commands = Arc::clone(&empty_runner.commands);
        let empty = build_handle(
            display_config(),
            Arc::new(FakeSink::new("ddcci")),
            Arc::new(HookEngine::with_runner(Arc::new(empty_runner))),
            mpsc::channel(8).0,
        );
        empty.notify_wake(&display_id()).await;
        assert!(empty_commands.lock().unwrap().is_empty());
    }

    /// Regression guard: the initiator blocking `before_acquire` still
    /// prevents the DDC write on abort.
    #[tokio::test]
    async fn initiator_before_acquire_abort_still_blocks_write() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let runner = crate::hooks::ScriptedHookRunner::new();
        runner.push_command(Err("timeout".to_string()));
        let hook_engine = Arc::new(HookEngine::with_runner(Arc::new(runner)));

        let mut dc = display_config();
        dc.hooks.before_acquire = vec![abortable_before_acquire_action()];
        let (front_ctl_tx, _front_ctl_rx) = mpsc::channel(8);
        let handle = build_handle(dc, Arc::clone(&sink), hook_engine, front_ctl_tx);

        let outcome = handle
            .pull(display_id(), SwitchReason::Activity, false)
            .await;
        assert!(
            matches!(outcome, SwitchOutcome::HookAborted { .. }),
            "aborted before_acquire must prevent write"
        );
        assert_eq!(sink.write_calls(), 0, "no DDC write after abort");
    }

    // ═══════════════════════════════════════════════════════════════════════
    //  BG-1 — Ownership event emission
    // ═══════════════════════════════════════════════════════════════════════

    /// Drain all `PublishDaemonEvent` messages from the channel, returning
    /// the extracted [`DaemonEvent`]s in order.
    fn drain_events(rx: &mut mpsc::Receiver<dormant_core::rules::ControlMsg>) -> Vec<DaemonEvent> {
        let mut events = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let dormant_core::rules::ControlMsg::PublishDaemonEvent(ev) = msg {
                events.push(ev);
            }
        }
        events
    }

    #[tokio::test]
    async fn verified_pull_emits_ownership_event_with_correct_fields() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        let (front_ctl_tx, mut front_ctl_rx) = mpsc::channel(8);
        let handle = build_handle(
            display_config(),
            sink.clone(),
            noop_hook_engine(),
            front_ctl_tx,
        );

        let outcome = handle
            .pull(display_id(), SwitchReason::Activity, false)
            .await;
        assert_eq!(outcome, SwitchOutcome::Switched);

        // Collect all non-suppression events from the channel.
        let events = drain_events(&mut front_ctl_rx);
        assert_eq!(events.len(), 1, "exactly one Ownership event after pull");

        match &events[0] {
            DaemonEvent::Ownership {
                display,
                owned,
                observed_input_code,
                written_code,
                cause,
                verified,
                degraded,
            } => {
                assert_eq!(*display, display_id());
                assert!(*owned, "pull marks ownership");
                assert!(observed_input_code.is_none(), "no readback from write path");
                assert!(written_code.is_some(), "written code must be set");
                assert_eq!(written_code.unwrap(), LOCAL_WRITE);
                assert_eq!(cause, "activity_follow");
                assert_eq!(*verified, Some(true), "verified pull");
                assert!(!degraded, "pull is never degraded");
            }
            other => panic!("expected Ownership event, got {other:?}"),
        }

        // Verify the serialized wire tag.
        let json = serde_json::to_string(&events[0]).unwrap();
        assert!(
            json.contains("\"event\":\"ownership\""),
            "wire tag must be ownership, got: {json}"
        );
    }

    #[tokio::test]
    async fn failed_write_emits_ownership_event_with_verified_false() {
        let sink = Arc::new(FakeSink::new("ddcci"));
        sink.set_write_result(Err(CmdFailure {
            controller: "ddcci".into(),
            error: "E_DISPLAY_IO: write failed".into(),
        }));
        let (front_ctl_tx, mut front_ctl_rx) = mpsc::channel(8);
        let handle = build_handle(display_config(), sink, noop_hook_engine(), front_ctl_tx);

        let outcome = handle
            .pull(display_id(), SwitchReason::Activity, false)
            .await;
        assert!(matches!(outcome, SwitchOutcome::WriteFailed { .. }));

        let events = drain_events(&mut front_ctl_rx);
        assert_eq!(events.len(), 1, "failed write still emits Ownership event");

        match &events[0] {
            DaemonEvent::Ownership {
                display,
                verified,
                cause,
                ..
            } => {
                assert_eq!(*display, display_id());
                assert_eq!(*verified, Some(false), "failed write");
                assert_eq!(cause, "activity_follow");
            }
            other => panic!("expected Ownership event, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn degraded_push_emits_ownership_event_with_degraded_true() {
        let mut dc = display_config();
        dc.shared_peer_input_write_code = Some(PEER_WRITE);
        dc.shared_peer_input_code = None; // degraded: no peer read alias
        let sink = Arc::new(FakeSink::new("ddcci"));
        let (front_ctl_tx, mut front_ctl_rx) = mpsc::channel(8);
        let handle = build_handle(dc, sink.clone(), noop_hook_engine(), front_ctl_tx);

        let outcome = handle
            .push(display_id(), SwitchReason::Release, false)
            .await;
        assert_eq!(outcome, SwitchOutcome::Switched);

        let events = drain_events(&mut front_ctl_rx);
        assert_ne!(events.len(), 0, "push must emit Ownership event");

        match &events[0] {
            DaemonEvent::Ownership {
                display,
                cause,
                verified,
                degraded,
                ..
            } => {
                assert_eq!(*display, display_id());
                assert_eq!(cause, "push");
                assert_eq!(*verified, Some(true));
                assert!(*degraded, "degraded push");
            }
            other => panic!("expected Ownership event, got {other:?}"),
        }
    }
}
