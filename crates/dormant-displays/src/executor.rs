//! Per-display [`DisplayExecutor`] — the wake-reliability core of `dormant`.
//!
//! Each display has one [`DisplayExecutor`] wrapping an *ordered chain* of
//! [`DisplayController`]s (e.g. `kwin-dpms` first, `ddcci` as fallback). The
//! executor implements [`dormant_core::traits::CommandSink`], so the rules
//! engine sees one object per display and is unaware of fallback or retry
//! behavior.
//!
//! ## Why one object per display?
//!
//! - The rules engine's [`dormant_core::state_machine`] issues commands
//!   against a [`DisplayId`], not a controller; the executor hides the
//!   controller chain.
//! - Wake retries must be scoped to *one* display — a flaky `KWin` on one
//!   monitor must not delay wakes on a different monitor.
//! - The "supersede in-flight" semantics (below) only make sense within one
//!   display: a wake on display A must not be interrupted by a blank on
//!   display B.
//!
//! ## Blank semantics
//!
//! Iterate the chain in order. For each controller that is both available
//! and supports the requested mode, attempt `blank(mode)`. The first Ok
//! wins. Per-controller failures are logged at `warn` and the next controller
//! is tried; the all-fail case logs `error` and returns a
//! [`dormant_core::types::CmdFailure`] whose `controller` field is the name
//! of the *last* controller attempted (or `"none-eligible"` if nothing was
//! eligible).
//!
//! ## Wake semantics — two-layer retry
//!
//! This executor owns the **inner** retry layer: a bounded *burst* of
//! `(initial + wake_retries)` rounds, with each round iterating the full
//! chain. Between rounds the executor sleeps for
//! `wake_retry_backoff * 2^round_index`, cancellation-aware so a fresh
//! blank can supersede the wake mid-burst (see below).
//!
//! The **outer** retry layer lives in
//! [`dormant_core::state_machine::DisplayStateMachine`]: when a wake
//! exhausts the inner burst, the state machine schedules another
//! `IssueWake` at `wake_retry_interval`. The two layers compose — a stuck
//! display will be retried forever (with exponentially growing gaps), but a
//! single transient failure is recovered in milliseconds without bothering
//! the state machine.
//!
//! ## Supersede semantics
//!
//! A [`CancellationToken`] is held in a `Mutex<Option<…>>`. Entering either
//! `blank()` or `wake()` swaps in a fresh token and cancels the previous
//! one, so:
//!
//! - the *between-round* sleep of an in-flight wake can be interrupted the
//!   instant a blank arrives (`tokio::select!` on the token vs. sleep);
//! - a fresh blank arriving *during* a round can skip the next controller
//!   in the chain — `is_cancelled()` is checked before each `wake()` call
//!   and an Err is returned immediately. The controller calls themselves
//!   are not cancelled mid-flight (they're short, each has its own
//!   timeout), so they surface a clean `CmdFailure` that the state
//!   machine's `cmd_gen` stale-detection discards.
//!
//! An empty controller chain short-circuits `wake()` to an immediate
//! `"none-eligible"` Err — the inter-round backoff must never fire when
//! there is no chain to iterate.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use dormant_core::config::defaults::DDC_WAKE_SETTLE;
use dormant_core::error::{DormantError, E_BLANK_FAILED, E_WAKE_FAILED};
use dormant_core::rules::{ControllerHealth, ControllerRole};
use dormant_core::traits::{
    CommandSink, DisplayController, INPUT_SOURCE_WRITE_UNSUPPORTED, InputSourceTarget, PanelState,
    WakeVerification,
};
use dormant_core::types::{BlankMode, CmdFailure, DisplayId};
use tokio_util::sync::CancellationToken;

use crate::blank_owner::BlankOwnerRegistry;
// ── RetrySettings ──────────────────────────────────────────────────────────────

/// Bounded retry parameters for the executor's wake burst.
///
/// Sourced from [`dormant_core::config::schema::RuleConfig`] fields
/// `wake_retries` (rounds after the initial attempt) and
/// `wake_retry_backoff` (base backoff; doubles per round).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetrySettings {
    /// Number of *retry* rounds after the initial attempt. Total rounds in a
    /// burst = `wake_retries + 1`.
    pub wake_retries: u32,
    /// Base backoff between rounds. Doubles per round index.
    pub wake_retry_backoff: Duration,
}

// ── DisplayExecutor ────────────────────────────────────────────────────────────

/// Per-display executor: ordered controller chain + supersede-aware retry.
///
/// Constructed once per display by [`crate::registry::build_controllers`] and
/// handed to [`dormant_core::rules::RulesEngine`] as a
/// [`CommandSink`].
pub struct DisplayExecutor {
    state: Arc<WakeChain>,
    /// The mode the rules engine will request on the blank path.
    #[allow(dead_code)]
    effective_mode: BlankMode,
    /// Cancel the previous request, including any pending verification.
    supersede: Mutex<Option<CancellationToken>>,
    wake_settle: Duration,
    wake_verification_stop: CancellationToken,
    #[cfg(test)]
    verification_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

struct WakeChain {
    /// Display this executor drives (for logging).
    display: DisplayId,
    /// Ordered chain — first controller is preferred.
    chain: Vec<Box<dyn DisplayController>>,
    /// Wake retry parameters.
    retry: RetrySettings,
    /// Per-controller health from the last blank/wake attempt.
    health: Mutex<Vec<ControllerHealth>>,
    /// Chain index of the controller that performed the *last successful*
    /// `blank()`. `None` before any successful blank, or once a wake
    /// attempted by this owner has itself succeeded.
    ///
    /// In-memory only — never serialized (no IPC/config/serde surface).
    /// `wake()`/`wake_once()` consult this so a display that was blanked by
    /// controller B (because A was unavailable or A doesn't support the
    /// blank mode) is *woken* by B first too, even if A has since become
    /// available and would otherwise win the normal chain-order race.
    /// Ownership is stronger than probe availability: the owner is always
    /// attempted first, `is_available()` or not (see `wake`/`wake_once`).
    ///
    /// Concurrency note: in production, `blank()` can be entered concurrently
    /// on the same executor — the rules dispatch fires `blank`/`wake` off a
    /// fire-and-forget `tokio::spawn`, and the emergency-wake / doctor
    /// `--exercise` paths share the same `CommandSink` handle. Two in-flight
    /// `blank()` calls can therefore complete out of logical order, and this
    /// field is a plain last-write-wins `Mutex<Option<usize>>` with no
    /// generation/ordering check — the same accepted model already used for
    /// the `health` field above. A stale write here just means `blank_owner`
    /// can momentarily point at a controller that isn't the *logically*
    /// latest blank's controller. That is not a correctness failure: the
    /// worst case is one wasted owner-first attempt on the wrong controller
    /// before the wake falls through the rest of the chain in normal order,
    /// exactly as if there had been no owner at all.
    blank_owners: std::sync::Arc<BlankOwnerRegistry>,
    chain_fingerprint: String,
}

impl Drop for DisplayExecutor {
    fn drop(&mut self) {
        self.wake_verification_stop.cancel();
    }
}

impl DisplayExecutor {
    /// Construct an executor.
    #[must_use]
    pub fn new(
        display: DisplayId,
        controllers: Vec<Box<dyn DisplayController>>,
        effective_mode: BlankMode,
        retry: RetrySettings,
    ) -> Self {
        let chain_fingerprint = controllers
            .iter()
            .map(|controller| controller.name())
            .collect::<Vec<_>>()
            .join(",");
        Self::with_blank_owners(
            display,
            controllers,
            effective_mode,
            retry,
            std::sync::Arc::new(BlankOwnerRegistry::new()),
            chain_fingerprint,
        )
    }

    /// Construct an executor backed by process-shared blank-owner state.
    #[must_use]
    pub fn with_blank_owners(
        display: DisplayId,
        controllers: Vec<Box<dyn DisplayController>>,
        effective_mode: BlankMode,
        retry: RetrySettings,
        blank_owners: std::sync::Arc<BlankOwnerRegistry>,
        chain_fingerprint: String,
    ) -> Self {
        Self {
            state: Arc::new(WakeChain {
                display,
                chain: controllers,
                retry,
                health: Mutex::new(Vec::new()),
                blank_owners,
                chain_fingerprint,
            }),
            effective_mode,
            supersede: Mutex::new(None),
            wake_settle: DDC_WAKE_SETTLE,
            wake_verification_stop: CancellationToken::new(),
            #[cfg(test)]
            verification_task: Mutex::new(None),
        }
    }

    /// Set the settle interval and stop deferred verification on shutdown.
    #[must_use]
    pub fn with_wake_verification(mut self, delay: Duration, shutdown: &CancellationToken) -> Self {
        self.wake_settle = delay;
        self.wake_verification_stop = shutdown.child_token();
        self
    }

    /// Run each controller's one-time [`DisplayController::probe`] in chain
    /// order. Failures are logged and the controller stays in the chain —
    /// `is_available` / `supported_modes` decide actual use at command time.
    ///
    /// The returned vector preserves chain order so callers can correlate
    /// outcomes with the configured chain.
    ///
    /// Also seeds [`Self::controller_health`] with one entry per controller
    /// reflecting its probe result — callers that check
    /// `controller_health()` after `probe_all()` can surface degraded-display
    /// cause before the first blank/wake attempt.
    ///
    /// # Panics
    ///
    /// Panics if the internal health [`Mutex`] is poisoned or a command
    /// already has a pending verification. Probe before issuing commands.
    pub async fn probe_all(&mut self) -> Vec<(String, Result<(), DormantError>)> {
        let state = Arc::get_mut(&mut self.state).expect("probe before issuing commands");
        let mut out = Vec::with_capacity(state.chain.len());
        let mut health: Vec<ControllerHealth> = Vec::with_capacity(state.chain.len());
        for (i, controller) in state.chain.iter_mut().enumerate() {
            let name = controller.name().to_string();
            let result = controller.probe().await;
            let role = if i == 0 {
                ControllerRole::Primary
            } else {
                ControllerRole::Fallback
            };
            if let Err(ref e) = result {
                tracing::warn!(
                    event = "display_probe_failed",
                    display = %state.display,
                    controller = %name,
                    error = %e,
                    "controller probe failed; staying in chain",
                );
                health.push(ControllerHealth {
                    name,
                    role,
                    healthy: false,
                    detail: Some(e.to_string()),
                });
            } else {
                health.push(ControllerHealth {
                    name,
                    role,
                    healthy: true,
                    detail: None,
                });
            }
            out.push((controller.name().to_string(), result));
        }
        *state
            .health
            .get_mut()
            .expect("DisplayExecutor health lock poisoned") = health;
        out
    }

    /// Union of every controller's `supported_modes()`.
    ///
    /// Used to validate that a display config's `blank_mode` and
    /// degraded-mode fallback are members of this set.
    #[must_use]
    pub fn effective_modes(&self) -> Vec<BlankMode> {
        let mut seen: HashSet<BlankMode> = HashSet::new();
        let mut out: Vec<BlankMode> = Vec::new();
        for c in &self.state.chain {
            for m in c.supported_modes() {
                if seen.insert(m) {
                    out.push(m);
                }
            }
        }
        out
    }

    /// Swap in a fresh supersede token and cancel the previous one. Returns
    /// the new token (held by the caller for cancellation-aware sleeps).
    fn rotate_supersede(&self) -> CancellationToken {
        let new_token = CancellationToken::new();
        let old_token = {
            let mut guard = self
                .supersede
                .lock()
                .expect("DisplayExecutor supersede lock poisoned");
            let old = guard.take();
            *guard = Some(new_token.clone());
            old
        };
        if let Some(old) = old_token {
            old.cancel();
        }
        new_token
    }

    /// Build the attempt order for a wake pass: the recorded blank `owner`
    /// (if any and still in range) first, then every other chain index in
    /// original configured order. Used by both `wake_once` and every round
    /// of `wake`'s retry burst so the two paths cannot drift apart.
    ///
    /// A stale owner index (chain shrank — not possible today, but kept
    /// defensive) is simply dropped rather than panicking.
    fn owner_first_order(owner: Option<usize>, len: usize) -> Vec<usize> {
        let owner = owner.filter(|&o| o < len);
        let mut order = Vec::with_capacity(len);
        if let Some(o) = owner {
            order.push(o);
        }
        for i in 0..len {
            if Some(i) != owner {
                order.push(i);
            }
        }
        order
    }

    /// Snapshot of the current blank owner — test-only introspection.
    #[cfg(test)]
    fn blank_owner_for_test(&self) -> Option<usize> {
        self.state
            .blank_owners
            .owner(&self.state.display, &self.state.chain_fingerprint)
    }

    fn schedule_wake_verification(
        &self,
        index: usize,
        supersede: CancellationToken,
        check: Option<WakeVerification>,
    ) {
        let Some(check) = check else { return };
        if supersede.is_cancelled() || self.wake_verification_stop.is_cancelled() {
            return;
        }
        let stop = self.wake_verification_stop.clone();
        let deadline = tokio::time::Instant::now() + self.wake_settle;
        let chain = Arc::downgrade(&self.state);
        let task = tokio::spawn(async move {
            tokio::select! {
                biased;
                () = stop.cancelled() => return,
                () = supersede.cancelled() => return,
                () = tokio::time::sleep_until(deadline) => {}
            }
            tokio::select! {
                biased;
                () = stop.cancelled() => {},
                () = finish_wake_verification(check, &supersede, || async {
                    if let Some(chain) = chain.upgrade() {
                        let _ = chain.wake_burst(&supersede, Some(index)).await;
                    }
                }) => {}
            }
        });
        #[cfg(test)]
        {
            *self.verification_task.lock().unwrap() = Some(task);
        }
        #[cfg(not(test))]
        drop(task);
    }

    #[cfg(test)]
    pub(crate) fn take_verification_task(&self) -> tokio::task::JoinHandle<()> {
        self.verification_task
            .lock()
            .unwrap()
            .take()
            .expect("wake must schedule a verification")
    }
}

async fn finish_wake_verification(
    check: WakeVerification,
    supersede: &CancellationToken,
    re_wake: impl AsyncFnOnce(),
) {
    // A command can supersede this wake while the panel read is in progress.
    if check.await && !supersede.is_cancelled() {
        re_wake().await;
    }
}

impl WakeChain {
    /// One bounded re-probe pass over the chain — called by
    /// [`CommandSink::blank`] after the main round fails (either zero
    /// eligible controllers OR every eligible controller I/O-failed).
    /// Issues `reprobe()` per controller, then re-evaluates
    /// `is_available` + `supported_modes` and retries `blank(mode)`.
    /// The caller gets `Ok(true)` if a controller sets the display to `mode`.
    /// The caller gets `Ok(false)` if no controller sets the display to `mode`.
    /// The caller gets `Err` if a new request cancels this request.
    ///
    /// Bounded to ONE pass — issue #114's reprobe discipline; the
    /// executor's wake-time retry/backoff is preserved for the
    /// wake-side recovery. On controller success, the executor updates `health`
    /// and records the controller as the owner. On a controller error, the
    /// executor updates `health` and `last_controller`.
    async fn reprobe_blank_pass(
        &self,
        mode: BlankMode,
        health: &mut [ControllerHealth],
        eligible_count: &mut usize,
        last_controller: &mut String,
        supersede_token: &CancellationToken,
    ) -> Result<bool, CmdFailure> {
        tracing::info!(
            event = "executor_reprobe",
            display = %self.display,
            "blank main round failed; attempting on-demand reprobe",
        );
        for (i, controller) in self.chain.iter().enumerate() {
            let _ = controller.reprobe().await;
            let available = controller.is_available().await;
            if supersede_token.is_cancelled() {
                return Err(CmdFailure {
                    controller: "superseded".to_string(),
                    error: format!("{E_BLANK_FAILED}: superseded by newer request"),
                });
            }
            if !available {
                continue;
            }
            if !controller.supported_modes().contains(&mode) {
                continue;
            }
            *eligible_count += 1;
            match controller.blank(mode).await {
                Ok(()) => {
                    health[i].healthy = true;
                    health[i].detail = None;
                    *self
                        .health
                        .lock()
                        .expect("DisplayExecutor health lock poisoned") = health.to_vec();
                    self.blank_owners
                        .record(&self.display, &self.chain_fingerprint, i);
                    return Ok(true);
                }
                Err(e) => {
                    health[i].healthy = false;
                    health[i].detail = Some(e.to_string());
                    *last_controller = controller.name().to_string();
                    tracing::warn!(
                        event = "blank_controller_failed",
                        display = %self.display,
                        controller = controller.name(),
                        error = %e,
                        context = "reprobe",
                    );
                }
            }
        }
        Ok(false)
    }
    #[allow(clippy::too_many_lines)]
    async fn run_blank(
        &self,
        mode: BlankMode,
        supersede_token: &CancellationToken,
    ) -> Result<(), CmdFailure> {
        let mut last_controller = String::from("none-eligible");
        let mut eligible_count: usize = 0;
        // Task 21 / issue #182: explicit flag for the "every eligible
        // controller I/O-failed" case. Without it we would have to
        // derive the condition from `last_controller != "none-eligible"`,
        // which is a stringly-typed proxy that breaks the moment any
        // controller name happens to match the sentinel.
        let mut any_eligible_failed = false;
        // One slot per chain position — updated in place so skipped
        // controllers are never masked (Must 2b).
        let mut health: Vec<ControllerHealth> = self
            .chain
            .iter()
            .enumerate()
            .map(|(i, c)| ControllerHealth {
                name: c.name().to_string(),
                role: if i == 0 {
                    ControllerRole::Primary
                } else {
                    ControllerRole::Fallback
                },
                healthy: false,
                detail: None,
            })
            .collect();

        for (i, controller) in self.chain.iter().enumerate() {
            let available = controller.is_available().await;
            if supersede_token.is_cancelled() {
                return Err(CmdFailure {
                    controller: "superseded".to_string(),
                    error: format!("{E_BLANK_FAILED}: superseded by newer request"),
                });
            }
            if !available {
                health[i].healthy = false;
                health[i].detail = Some("controller unavailable".to_string());
                continue;
            }
            if !controller.supported_modes().contains(&mode) {
                health[i].healthy = false;
                health[i].detail = Some("mode not supported".to_string());
                continue;
            }
            eligible_count += 1;
            match controller.blank(mode).await {
                Ok(()) => {
                    health[i].healthy = true;
                    health[i].detail = None;
                    *self
                        .health
                        .lock()
                        .expect("DisplayExecutor health lock poisoned") = health;
                    // Record the owner only now, after the result that
                    // licenses it (this Ok) is final — a later successful
                    // blank replaces the owner; an all-failed blank (below)
                    // never reaches this line, so the prior owner survives.
                    self.blank_owners
                        .record(&self.display, &self.chain_fingerprint, i);
                    return Ok(());
                }
                Err(e) => {
                    health[i].healthy = false;
                    health[i].detail = Some(e.to_string());
                    tracing::warn!(
                        event = "blank_controller_failed",
                        display = %self.display,
                        controller = controller.name(),
                        error = %e,
                    );
                    last_controller = controller.name().to_string();
                    any_eligible_failed = true;
                }
            }
        }

        // One bounded re-probe heal before failing — when probe_all
        // initially missed a controller (e.g. ddcci display was disconnected
        // at startup), the first command after reattach must re-probe the
        // chain instead of staying dead until restart (issue #114).
        //
        // Task 21 / issue #182: trigger the reprobe on either zero
        // eligible controllers OR a fully failed eligible chain — a
        // previously-OK controller whose I/O now fails (cable just
        // reconnected, controller's cached state stale) is the
        // canonical hotplug symptom. The reprobe is still bounded to a
        // single pass; the retry/backoff of the executor's main wake
        // path is preserved.
        if (eligible_count == 0 || any_eligible_failed)
            && self
                .reprobe_blank_pass(
                    mode,
                    &mut health,
                    &mut eligible_count,
                    &mut last_controller,
                    supersede_token,
                )
                .await?
        {
            return Ok(());
        }

        tracing::error!(
            event = "blank_failed",
            display = %self.display,
            mode = ?mode,
            eligible = eligible_count,
            last_controller = %last_controller,
            "blank failed across the entire chain",
        );
        *self
            .health
            .lock()
            .expect("DisplayExecutor health lock poisoned") = health;
        Err(CmdFailure {
            controller: last_controller,
            error: format!("{E_BLANK_FAILED}: no controller succeeded (mode={mode:?})"),
        })
    }

    async fn run_wake_once(
        &self,
        supersede_token: &CancellationToken,
    ) -> Result<(usize, Option<WakeVerification>), CmdFailure> {
        // Single round through the chain — no retries, no backoff. Used by
        // the emergency-wake path so a panic-recovery command returns fast.
        if self.chain.is_empty() {
            return Err(CmdFailure {
                controller: "none-eligible".into(),
                error: format!("{E_WAKE_FAILED}: empty controller chain"),
            });
        }

        let owner = self
            .blank_owners
            .owner(&self.display, &self.chain_fingerprint);
        let order = DisplayExecutor::owner_first_order(owner, self.chain.len());

        for i in order {
            let controller = &self.chain[i];
            let is_owner_attempt = owner == Some(i);
            if supersede_token.is_cancelled() {
                return Err(CmdFailure {
                    controller: "superseded".to_string(),
                    error: format!("{E_WAKE_FAILED}: superseded by blank"),
                });
            }
            // Ownership is stronger than probe availability: the owner is
            // attempted regardless of `is_available()`. Non-owner
            // candidates are still gated as before.
            let available = is_owner_attempt || controller.is_available().await;
            if supersede_token.is_cancelled() {
                return Err(CmdFailure {
                    controller: "superseded".to_string(),
                    error: format!("{E_WAKE_FAILED}: superseded by blank"),
                });
            }
            if !available {
                continue;
            }
            if let Ok(check) = controller.wake_with_verification(true).await {
                if supersede_token.is_cancelled() {
                    return Err(CmdFailure {
                        controller: "superseded".to_string(),
                        error: format!("{E_WAKE_FAILED}: superseded by blank"),
                    });
                }
                if is_owner_attempt {
                    self.blank_owners
                        .clear_if_owner(&self.display, &self.chain_fingerprint, i);
                }
                return Ok((i, check));
            }
        }

        // On-demand re-probe before failing — same heal as blank path.
        // A single attempt without eligibility counting means we re-probe
        // unconditionally before the final Err.
        tracing::info!(
            event = "executor_reprobe",
            display = %self.display,
            "all wake_once attempts failed; attempting on-demand reprobe",
        );
        for (i, controller) in self.chain.iter().enumerate() {
            if supersede_token.is_cancelled() {
                return Err(CmdFailure {
                    controller: "superseded".to_string(),
                    error: format!("{E_WAKE_FAILED}: superseded by blank"),
                });
            }
            let _ = controller.reprobe().await;
            let is_owner_attempt = owner == Some(i);
            if !is_owner_attempt && !controller.is_available().await {
                continue;
            }
            if supersede_token.is_cancelled() {
                // Do not update health on supersede — no real controller
                // attempt was made here.
                return Err(CmdFailure {
                    controller: "superseded".to_string(),
                    error: format!("{E_WAKE_FAILED}: superseded by blank"),
                });
            }
            if let Ok(check) = controller.wake_with_verification(true).await {
                if supersede_token.is_cancelled() {
                    return Err(CmdFailure {
                        controller: "superseded".to_string(),
                        error: format!("{E_WAKE_FAILED}: superseded by blank"),
                    });
                }
                // The owner's wake succeeded: clear it.  A non-owner fallback
                // success (above, implicitly — `is_owner_attempt` is false there)
                // leaves the owner in place, per invariant.
                if is_owner_attempt {
                    self.blank_owners
                        .clear_if_owner(&self.display, &self.chain_fingerprint, i);
                }
                return Ok((i, check));
            }
        }

        if supersede_token.is_cancelled() {
            return Err(CmdFailure {
                controller: "superseded".to_string(),
                error: format!("{E_WAKE_FAILED}: superseded by blank"),
            });
        }
        Err(CmdFailure {
            controller: "exhausted".into(),
            error: format!("{E_WAKE_FAILED}: no controller succeeded in single attempt"),
        })
    }

    #[allow(clippy::too_many_lines)] // owner-first ordering + per-round retry/backoff/supersede bookkeeping form one sequential protocol; extracting helpers would scatter the invariants
    async fn wake_burst(
        &self,
        supersede_token: &CancellationToken,
        unverified: Option<usize>,
    ) -> Result<(usize, Option<WakeVerification>), CmdFailure> {
        let request_verification = unverified.is_none();
        // Empty-chain short-circuit: never enter the retry loop (and its
        // inter-round sleeps) when there is nothing to iterate. A display
        // misconfigured with no controllers should fail immediately, not
        // burn through N×backoff virtual time first.
        if self.chain.is_empty() {
            return Err(CmdFailure {
                controller: "none-eligible".to_string(),
                error: format!("{E_WAKE_FAILED}: empty controller chain"),
            });
        }

        let total_rounds = self
            .retry
            .wake_retries
            .checked_add(1)
            .expect("wake_retries overflow");

        // One slot per chain position — updated in place across retries so
        // the final Vec has exactly one row per controller (Must 2a).
        let mut health: Vec<ControllerHealth> = self
            .chain
            .iter()
            .enumerate()
            .map(|(i, c)| ControllerHealth {
                name: c.name().to_string(),
                role: if i == 0 {
                    ControllerRole::Primary
                } else {
                    ControllerRole::Fallback
                },
                healthy: false,
                detail: None,
            })
            .collect();

        // Read the blank owner once, before the burst starts: any blank
        // arriving mid-burst supersedes this wake via `rotate_supersede()`
        // (checked below), so the owner cannot change out from under a
        // wake that is still running. The same order is reused for every
        // round — one helper, so `wake_once` and `wake` cannot drift.
        let owner = self
            .blank_owners
            .owner(&self.display, &self.chain_fingerprint);
        // Another controller can report success before the DDC controller
        // gets a chance to correct the unverified write.
        let order = DisplayExecutor::owner_first_order(unverified.or(owner), self.chain.len());

        for round in 0..total_rounds {
            for &i in &order {
                let controller = &self.chain[i];
                let is_owner_attempt = owner == Some(i);
                // Mid-round supersede: a blank arriving between controller
                // calls aborts the rest of the chain (and the burst) without
                // waiting for the next inter-round sleep. The token was
                // swapped-and-cancelled by the blank's `rotate_supersede()`.
                if supersede_token.is_cancelled() {
                    // Do not update health on supersede — no real controller
                    // attempt was made here.
                    return Err(CmdFailure {
                        controller: "superseded".to_string(),
                        error: format!("{E_WAKE_FAILED}: superseded by blank"),
                    });
                }
                // Ownership is stronger than probe availability: the owner
                // is attempted regardless of `is_available()`. Non-owner
                // candidates are still gated as before.
                let available =
                    is_owner_attempt || unverified == Some(i) || controller.is_available().await;
                if supersede_token.is_cancelled() {
                    return Err(CmdFailure {
                        controller: "superseded".to_string(),
                        error: format!("{E_WAKE_FAILED}: superseded by blank"),
                    });
                }
                if !available {
                    health[i].healthy = false;
                    health[i].detail = Some("controller unavailable".to_string());
                    continue;
                }
                // Wake is mode-independent: any available controller is
                // eligible to wake the display, regardless of which blank
                // modes it supports.
                match controller
                    .wake_with_verification(request_verification)
                    .await
                {
                    Ok(check) => {
                        // Must 1: a blank that superseded while this wake
                        // call was in flight must NOT commit wake health and
                        // must NOT return Ok — the blank is the last command.
                        if supersede_token.is_cancelled() {
                            return Err(CmdFailure {
                                controller: "superseded".to_string(),
                                error: format!("{E_WAKE_FAILED}: superseded by blank"),
                            });
                        }
                        health[i].healthy = true;
                        health[i].detail = None;
                        *self
                            .health
                            .lock()
                            .expect("DisplayExecutor health lock poisoned") = health;
                        if is_owner_attempt {
                            // The owner's wake succeeded: clear it. A
                            // non-owner fallback success (below, implicitly
                            // — `is_owner_attempt` is false there) leaves
                            // the owner in place, per invariant.
                            self.blank_owners.clear_if_owner(
                                &self.display,
                                &self.chain_fingerprint,
                                i,
                            );
                        }
                        return Ok((i, check));
                    }
                    Err(e) => {
                        health[i].healthy = false;
                        health[i].detail = Some(e.to_string());
                        tracing::warn!(
                            event = "wake_controller_failed",
                            display = %self.display,
                            controller = controller.name(),
                            round,
                            error = %e,
                        );
                    }
                }
            }

            // Between-round backoff: double per round index. Cancellable so a
            // fresh blank can interrupt a stuck wake burst.
            if round + 1 < total_rounds {
                let multiplier = 1u32.checked_shl(round).unwrap_or(u32::MAX);
                let backoff = self.retry.wake_retry_backoff.saturating_mul(multiplier);
                tokio::select! {
                    () = supersede_token.cancelled() => {
                        return Err(CmdFailure {
                            controller: "superseded".to_string(),
                            error: format!("{E_WAKE_FAILED}: superseded by blank"),
                        });
                    }
                    () = tokio::time::sleep(backoff) => {}
                }
            }
        }

        tracing::error!(
            event = "wake_failed",
            display = %self.display,
            rounds = total_rounds,
            "wake burst exhausted",
        );
        *self
            .health
            .lock()
            .expect("DisplayExecutor health lock poisoned") = health;

        // On-demand re-probe before failing (issue #114 / MUST 3).
        tracing::info!(
            event = "executor_reprobe",
            display = %self.display,
            "all wake rounds exhausted; attempting on-demand reprobe",
        );
        for (i, controller) in self.chain.iter().enumerate() {
            if supersede_token.is_cancelled() {
                return Err(CmdFailure {
                    controller: "superseded".to_string(),
                    error: format!("{E_WAKE_FAILED}: superseded by blank"),
                });
            }
            let _ = controller.reprobe().await;
            let is_owner_attempt = owner == Some(i);
            if !is_owner_attempt && unverified != Some(i) && !controller.is_available().await {
                continue;
            }
            if supersede_token.is_cancelled() {
                return Err(CmdFailure {
                    controller: "superseded".to_string(),
                    error: format!("{E_WAKE_FAILED}: superseded by blank"),
                });
            }
            if let Ok(check) = controller
                .wake_with_verification(request_verification)
                .await
            {
                if supersede_token.is_cancelled() {
                    return Err(CmdFailure {
                        controller: "superseded".to_string(),
                        error: format!("{E_WAKE_FAILED}: superseded by blank"),
                    });
                }
                // The owner's wake succeeded: clear it.  A non-owner fallback
                // success (above, implicitly — `is_owner_attempt` is false there)
                // leaves the owner in place, per invariant.
                if is_owner_attempt {
                    self.blank_owners
                        .clear_if_owner(&self.display, &self.chain_fingerprint, i);
                }
                return Ok((i, check));
            }
        }

        if supersede_token.is_cancelled() {
            return Err(CmdFailure {
                controller: "superseded".to_string(),
                error: format!("{E_WAKE_FAILED}: superseded by blank"),
            });
        }
        Err(CmdFailure {
            controller: "exhausted".to_string(),
            error: format!("{E_WAKE_FAILED}: burst exhausted after {total_rounds} rounds"),
        })
    }
}

#[async_trait]
impl CommandSink for DisplayExecutor {
    fn last_power_on(&self) -> Option<tokio::time::Instant> {
        self.state
            .chain
            .iter()
            .filter_map(|c| c.last_power_on())
            .max()
    }

    async fn blank(&self, mode: BlankMode) -> Result<(), CmdFailure> {
        self.state.run_blank(mode, &self.rotate_supersede()).await
    }

    async fn wake_once(&self) -> Result<(), CmdFailure> {
        let supersede = self.rotate_supersede();
        let (index, check) = self.state.run_wake_once(&supersede).await?;
        self.schedule_wake_verification(index, supersede, check);
        Ok(())
    }

    async fn wake(&self) -> Result<(), CmdFailure> {
        let supersede = self.rotate_supersede();
        let (index, check) = self.state.wake_burst(&supersede, None).await?;
        self.schedule_wake_verification(index, supersede, check);
        Ok(())
    }

    fn controller_health(&self) -> Vec<ControllerHealth> {
        self.state
            .health
            .lock()
            .expect("DisplayExecutor health lock poisoned")
            .clone()
    }

    /// Walk the configured chain and return the first non-`None` panel
    /// state reported by a controller's [`DisplayController::read_state`].
    ///
    /// Mirrors the chain semantics used by `blank` / `wake`: the first
    /// controller that can read the panel wins.  Used by the
    /// `ControlMsg::Exercise` handler so a chain with a primary controller
    /// that has no readback falls through to a fallback that does
    /// (e.g. a `samsung-tizen` primary that has no port-1516 backlight
    /// paired with a `ddcci` fallback that does).  Returns `None` if no
    /// controller in the chain supports readback — the honest answer that
    /// the exercise handler renders as `Unconfirmable`.
    async fn read_state(&self) -> Option<PanelState> {
        for controller in &self.state.chain {
            if let Some(state) = controller.read_state().await {
                return Some(state);
            }
        }
        None
    }

    /// Walk the configured chain and return the first non-`None` panel
    /// state reported by a controller's
    /// [`DisplayController::read_state_sampled`] — the sampler-priority
    /// twin of [`Self::read_state`], used by the periodic wear-tracking
    /// poll (spec §4.3).
    ///
    /// This override is **mandatory**, not cosmetic (P1): the
    /// [`CommandSink::read_state_sampled`] trait default merely delegates
    /// to `read_state()` (command priority), which would silently drop
    /// sampler priority at exactly this boundary — the one place the
    /// engine ever talks to a display is through this trait object, not
    /// through the concrete controller chain.
    async fn read_state_sampled(&self) -> Option<PanelState> {
        for controller in &self.state.chain {
            if let Some(state) = controller.read_state_sampled().await {
                return Some(state);
            }
        }
        None
    }

    /// Walk the configured chain for an active input-source read at sampler
    /// priority. Controllers without readback fall through; if none succeeds,
    /// the last attempted-read error is preserved for coordination and doctor
    /// consumers to distinguish it from absent readback.
    ///
    /// # Errors
    ///
    /// Returns the last controller error when no controller reports an input
    /// source successfully.
    async fn read_input_source_sampled(&self) -> Result<Option<u8>, String> {
        let mut last_error = None;
        for controller in &self.state.chain {
            match controller.read_input_source_sampled().await {
                Ok(Some(code)) => return Ok(Some(code)),
                Ok(None) => {}
                Err(error) => last_error = Some(error),
            }
        }
        match last_error {
            Some(error) => Err(error),
            None => Ok(None),
        }
    }

    async fn read_input_source(&self) -> Result<Option<u8>, String> {
        let mut last_error = None;
        for controller in &self.state.chain {
            match controller.read_input_source().await {
                Ok(Some(code)) => return Ok(Some(code)),
                Ok(None) => {}
                Err(error) => last_error = Some(error),
            }
        }
        match last_error {
            Some(error) => Err(error),
            None => Ok(None),
        }
    }

    async fn ensure_powered_on(&self) -> Result<bool, String> {
        let mut last_error = None;
        for controller in &self.state.chain {
            match controller.ensure_powered_on().await {
                Ok(true) => return Ok(true),
                Ok(false) => {}
                Err(error) => last_error = Some(format!("{}: {error}", controller.name())),
            }
        }
        match last_error {
            Some(error) => Err(error),
            None => Ok(false),
        }
    }

    /// Re-probe every controller in the chain once so a stale transport handle
    /// can be rebuilt without issuing a blank or wake command.
    async fn reprobe(&self) -> Result<(), String> {
        let mut last_error = None;
        let mut succeeded = false;
        for controller in &self.state.chain {
            match controller.reprobe().await {
                Ok(()) => succeeded = true,
                Err(error) => last_error = Some(format!("{}: {error}", controller.name())),
            }
        }
        if succeeded {
            Ok(())
        } else {
            Err(last_error.unwrap_or_else(|| "display chain has no controllers".to_string()))
        }
    }

    /// Select the input source through the first controller that exposes a
    /// write surface. Unsupported controllers are skipped; an I/O failure
    /// from the selected writer is final so claim orchestration can retain
    /// ownership and run its failure compensation.
    async fn write_input_source(&self, target: InputSourceTarget) -> Result<(), CmdFailure> {
        for controller in &self.state.chain {
            match controller.write_input_source(target).await {
                Ok(()) => return Ok(()),
                Err(error) if error.error == INPUT_SOURCE_WRITE_UNSUPPORTED => {}
                Err(error) => return Err(error),
            }
        }

        Err(CmdFailure {
            controller: "none-eligible".to_string(),
            error: INPUT_SOURCE_WRITE_UNSUPPORTED.to_string(),
        })
    }

    /// Walk the configured chain and return the first non-`None`
    /// usage-hours reading — mirrors [`Self::read_state`]'s chain-walk
    /// shape exactly. Used once, at wear-ledger seeding time (task T7),
    /// so a chain with a primary controller that has no usage-hours
    /// readback (e.g. `command`, `kwin-dpms`) falls through to a `ddcci`
    /// fallback that does.
    async fn read_usage_hours(&self) -> Option<u32> {
        for controller in &self.state.chain {
            if let Some(hours) = controller.read_usage_hours().await {
                return Some(hours);
            }
        }
        None
    }

    /// Walk the configured chain and return the first non-`None`
    /// panel-derived identity — mirrors [`Self::read_usage_hours`]'s
    /// chain-walk shape exactly (T7 review M1). Used once, at wear-ledger
    /// creation time, so a chain with a primary controller that has no
    /// panel identity (e.g. `command`, `kwin-dpms`) falls through to a
    /// `ddcci`/`samsung-tizen` fallback that does.
    fn panel_identity(&self) -> Option<String> {
        for controller in &self.state.chain {
            if let Some(id) = controller.panel_identity() {
                return Some(id);
            }
        }
        None
    }

    fn wear_identity(&self) -> Option<String> {
        self.state
            .chain
            .iter()
            .find_map(|controller| controller.wear_identity())
    }

    /// Walk the configured chain and return the first non-`None`
    /// cross-machine claim identity — mirrors [`Self::panel_identity`]'s
    /// chain-walk shape exactly (spec F5). Used by the claim broadcast to
    /// match the same physical panel across paired machines; a chain with a
    /// primary controller that has no EDID identity (e.g. `command`,
    /// `kwin-dpms`) falls through to a `ddcci` fallback that does.
    fn claim_identity(&self) -> Option<String> {
        for controller in &self.state.chain {
            if let Some(id) = controller.claim_identity() {
                return Some(id);
            }
        }
        None
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[allow(clippy::uninlined_format_args)]
mod tests {
    use super::*;
    use dormant_core::config::defaults::{COMMAND_TIMEOUT, SAMSUNG_RESTORE_BACKLIGHT};
    use dormant_core::config::schema::DisplayConfig;
    use dormant_core::wear::PanelType;
    use std::collections::VecDeque;
    use std::future::Future;
    use std::sync::Arc;
    use tokio::sync::Notify;

    #[tokio::test(start_paused = true)]
    async fn wake_verification_blank_after_read_does_not_enter_rewake() {
        use crate::ddc_lock::PanelLocks;
        use crate::ddcci::DdcciController;
        use crate::vcp_ops::{FakeVcp, VcpDisplayInfo, VcpOps, VcpPriority};
        use std::cell::Cell;

        let ident = "i2c-dev:56 DEL DELL U2723QE";
        let fake = Arc::new(FakeVcp::new(vec![VcpDisplayInfo {
            ident_string: ident.into(),
            manufacturer: None,
            model: None,
            serial: None,
        }]));
        fake.expect_get(ident, 0xd6, Ok(1));
        let mut executor = DisplayExecutor::new(
            DisplayId("panel".into()),
            vec![Box::new(DdcciController::with_ops(
                None,
                80,
                BlankMode::PowerOff,
                Arc::clone(&fake) as Arc<dyn VcpOps>,
                &PanelLocks::new(),
            ))],
            BlankMode::PowerOff,
            RetrySettings {
                wake_retries: 0,
                wake_retry_backoff: Duration::ZERO,
            },
        );
        for (_, result) in executor.probe_all().await {
            result.unwrap();
        }
        fake.expect_set(ident, 0xd6, 1, Ok(()));
        fake.expect_get(ident, 0xd6, Ok(5));
        fake.expect_set(ident, 0xd6, 5, Ok(()));
        fake.expect_get(ident, 0xd6, Ok(5));
        fake.expect_set(ident, 0xd6, 1, Ok(()));

        let supersede = executor.rotate_supersede();
        let (index, check) = executor.state.wake_burst(&supersede, None).await.unwrap();
        let check = check.expect("DDC must supply a check after the ACK");
        let off_observed = Arc::new(Notify::new());
        let blank_finished = Arc::new(Notify::new());
        let read = {
            let off_observed = Arc::clone(&off_observed);
            let blank_finished = Arc::clone(&blank_finished);
            Box::pin(async move {
                let off = check.await;
                assert!(off, "the fake must finish the D6 read and report off");
                off_observed.notify_one();
                blank_finished.notified().await;
                off
            })
        };
        let burst_entries = Cell::new(0);
        let finish = finish_wake_verification(read, &supersede, async || {
            burst_entries.set(burst_entries.get() + 1);
            let _ = executor.state.wake_burst(&supersede, Some(index)).await;
        });
        let blank = async {
            off_observed.notified().await;
            executor.blank(BlankMode::PowerOff).await.unwrap();
            blank_finished.notify_one();
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(finish, blank)
        })
        .await
        .unwrap();

        assert_eq!(
            fake.set_calls(),
            [
                (0xd6, 1, VcpPriority::Command),
                (0xd6, 5, VcpPriority::Command)
            ],
            "a blank after the D6 read must leave zero re-wake writes",
        );
        assert_eq!(
            burst_entries.get(),
            0,
            "a blank after the D6 read must stop burst re-entry"
        );
    }

    #[test]
    fn wake_order_discards_an_owner_at_the_chain_length() {
        assert_eq!(
            DisplayExecutor::owner_first_order(Some(1), 1),
            vec![0],
            "a stale owner must not be used as a controller index"
        );
    }

    // ── FakeController ─────────────────────────────────────────────────────

    /// Scripted [`DisplayController`] for executor tests — shared via
    /// `Arc<Mutex<…>>` so the test can inspect the call log after the
    /// executor has returned.
    #[derive(Clone)]
    struct FakeController {
        name: &'static str,
        inner: Arc<Mutex<FakeInner>>,
    }

    #[derive(Default)]
    struct AvailabilityGate {
        entered: Notify,
        release: Notify,
    }

    #[derive(Default)]
    struct FakeInner {
        last_power_on: Option<tokio::time::Instant>,
        modes: Vec<BlankMode>,
        available: bool,
        availability_gates: VecDeque<Option<Arc<AvailabilityGate>>>,
        /// Scripted `probe()` result.  `None` → default `Ok(())`.
        probe_result: Option<Result<(), DormantError>>,
        blank_results: VecDeque<Result<(), CmdFailure>>,
        wake_results: VecDeque<Result<(), CmdFailure>>,
        log: Vec<(String, &'static str)>,
        /// Optional delay applied at the START of `blank()` (after logging)
        /// — used by mid-round supersede tests so a controller "occupies"
        /// the burst for a measurable amount of virtual time.
        blank_delay: Duration,
        /// Same as `blank_delay` but for `wake()`.
        wake_delay: Duration,
        /// Signals that `reprobe()` has entered the recovery pass.
        reprobe_entered: Arc<tokio::sync::Notify>,
        /// Scripted [`DisplayController::read_usage_hours`] response — used
        /// by the T5 chain-walk test (test 2).
        usage_hours: Option<u32>,
        sampled_state: Option<PanelState>,
        /// Scripted [`DisplayController::panel_identity`] response — used
        /// by the T7 chain-walk test.
        panel_identity: Option<String>,
        wear_identity: Option<String>,
        /// Scripted [`DisplayController::claim_identity`] response — used
        /// by the F5 chain-walk test.
        claim_identity: Option<String>,
        /// Scripted [`DisplayController::read_input_source_sampled`] responses.
        input_sources: VecDeque<Result<Option<u8>, String>>,
        /// Scripted [`DisplayController::write_input_source`] responses.
        input_source_writes: VecDeque<Result<(), CmdFailure>>,
        power_checks: VecDeque<Result<bool, String>>,
        command_input_source: Option<u8>,
    }

    impl FakeController {
        fn new(name: &'static str, modes: Vec<BlankMode>) -> Self {
            Self {
                name,
                inner: Arc::new(Mutex::new(FakeInner {
                    modes,
                    available: true,
                    ..Default::default()
                })),
            }
        }

        fn set_available(&self, v: bool) {
            self.inner.lock().unwrap().available = v;
        }

        fn pause_availability_after(&self, skip: usize) -> Arc<AvailabilityGate> {
            let gate = Arc::new(AvailabilityGate::default());
            let mut inner = self.inner.lock().unwrap();
            inner
                .availability_gates
                .extend(std::iter::repeat_n(None, skip));
            inner.availability_gates.push_back(Some(Arc::clone(&gate)));
            gate
        }

        fn set_probe_result(&self, r: Result<(), DormantError>) {
            self.inner.lock().unwrap().probe_result = Some(r);
        }

        /// Consume and return the scripted probe result, or `Ok(())`.
        fn take_probe_result(&self) -> Result<(), DormantError> {
            self.inner
                .lock()
                .unwrap()
                .probe_result
                .take()
                .unwrap_or(Ok(()))
        }

        fn push_blank_result(&self, r: Result<(), CmdFailure>) {
            self.inner.lock().unwrap().blank_results.push_back(r);
        }

        fn push_wake_result(&self, r: Result<(), CmdFailure>) {
            self.inner.lock().unwrap().wake_results.push_back(r);
        }

        #[allow(dead_code)] // not all tests exercise the blank path with a delay
        fn set_blank_delay(&self, d: Duration) {
            self.inner.lock().unwrap().blank_delay = d;
        }

        fn set_wake_delay(&self, d: Duration) {
            self.inner.lock().unwrap().wake_delay = d;
        }

        fn reprobe_entered(&self) -> Arc<tokio::sync::Notify> {
            Arc::clone(&self.inner.lock().unwrap().reprobe_entered)
        }

        fn set_usage_hours(&self, hours: Option<u32>) {
            self.inner.lock().unwrap().usage_hours = hours;
        }

        fn set_panel_identity(&self, id: Option<String>) {
            self.inner.lock().unwrap().panel_identity = id;
        }

        fn set_claim_identity(&self, id: Option<String>) {
            self.inner.lock().unwrap().claim_identity = id;
        }

        fn push_input_source(&self, result: Result<Option<u8>, String>) {
            self.inner.lock().unwrap().input_sources.push_back(result);
        }

        fn push_input_source_write(&self, result: Result<(), CmdFailure>) {
            self.inner
                .lock()
                .unwrap()
                .input_source_writes
                .push_back(result);
        }

        fn count_op(&self, op: &'static str) -> usize {
            self.inner
                .lock()
                .unwrap()
                .log
                .iter()
                .filter(|(_, o)| *o == op)
                .count()
        }
    }

    fn chain_config() -> DisplayConfig {
        DisplayConfig {
            output_panel: None,
            controllers: vec!["command".into()],
            scope: dormant_core::config::DisplayScope::Private,
            shared_input_code: None,
            shared_input_write_code: None,
            shared_peer_input_code: None,
            shared_peer_input_write_code: None,
            hooks: dormant_core::config::HookSlots::default(),
            blank_mode: Some(BlankMode::PowerOff),
            degraded_mode: None,
            ladder: vec![],
            screensaver: None,
            output: None,
            ddc_display: Some("1-1".into()),
            host: None,
            wol_mac: None,
            blank_command: Some("blank".into()),
            wake_command: Some("wake".into()),
            modes: Some(vec![BlankMode::PowerOff]),
            ha_url: None,
            blank_service: None,
            blank_data: None,
            wake_service: None,
            wake_data: None,
            command_timeout: COMMAND_TIMEOUT,
            restore_brightness: 80,
            samsung_restore_backlight: SAMSUNG_RESTORE_BACKLIGHT,
            treat_unreachable_as_blanked: true,
            panel_type: PanelType::Unknown,
            power_off_opt_in: false,
            compositor_output: None,
            sampling: None,
        }
    }

    #[async_trait]
    impl DisplayController for FakeController {
        fn last_power_on(&self) -> Option<tokio::time::Instant> {
            self.inner.lock().unwrap().last_power_on
        }

        fn name(&self) -> &'static str {
            self.name
        }

        fn supported_modes(&self) -> Vec<BlankMode> {
            self.inner.lock().unwrap().modes.clone()
        }

        async fn probe(&mut self) -> Result<(), DormantError> {
            self.take_probe_result()
        }

        async fn reprobe(&self) -> Result<(), DormantError> {
            // Mirror the real controllers (ddcci::reprobe -> probe_now): a
            // scripted Ok probe result heals availability — this is what lets
            // tests flip a controller from dead-at-startup to reachable and
            // exercise the executor's zero-available heal. With no scripted
            // result the fake keeps its manual `set_available` state, so
            // existing unavailable-chain tests are unaffected.
            let entered = {
                let mut g = self.inner.lock().unwrap();
                g.log.push((self.name.to_string(), "reprobe"));
                Arc::clone(&g.reprobe_entered)
            };
            entered.notify_waiters();
            tokio::task::yield_now().await;
            let mut g = self.inner.lock().unwrap();
            match g.probe_result.take() {
                Some(Ok(())) => {
                    g.available = true;
                    Ok(())
                }
                Some(Err(e)) => Err(e),
                None => Ok(()),
            }
        }

        async fn is_available(&self) -> bool {
            let (available, gate) = {
                let mut g = self.inner.lock().unwrap();
                g.log.push((self.name.to_string(), "is_available"));
                (g.available, g.availability_gates.pop_front().flatten())
            };
            if let Some(gate) = gate {
                gate.entered.notify_one();
                gate.release.notified().await;
            }
            available
        }

        async fn blank(&self, _mode: BlankMode) -> Result<(), CmdFailure> {
            // Log first, then read+clear the delay under the lock so we
            // don't hold the lock across an await.
            let delay = {
                let mut g = self.inner.lock().unwrap();
                g.log.push((self.name.to_string(), "blank"));
                g.blank_delay
            };
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let mut g = self.inner.lock().unwrap();
            g.blank_results.pop_front().unwrap_or(Ok(()))
        }

        async fn wake(&self) -> Result<(), CmdFailure> {
            let delay = {
                let mut g = self.inner.lock().unwrap();
                g.log.push((self.name.to_string(), "wake"));
                g.wake_delay
            };
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let mut g = self.inner.lock().unwrap();
            g.wake_results.pop_front().unwrap_or(Ok(()))
        }

        async fn read_usage_hours(&self) -> Option<u32> {
            self.inner.lock().unwrap().usage_hours
        }

        async fn read_state_sampled(&self) -> Option<PanelState> {
            self.inner.lock().unwrap().sampled_state.clone()
        }

        async fn read_input_source_sampled(&self) -> Result<Option<u8>, String> {
            self.inner
                .lock()
                .unwrap()
                .input_sources
                .pop_front()
                .unwrap_or(Ok(None))
        }

        async fn ensure_powered_on(&self) -> Result<bool, String> {
            let mut state = self.inner.lock().unwrap();
            state.log.push((self.name.to_string(), "ensure_powered_on"));
            state.power_checks.pop_front().unwrap_or(Ok(false))
        }

        async fn read_input_source(&self) -> Result<Option<u8>, String> {
            Ok(self.inner.lock().unwrap().command_input_source)
        }

        async fn write_input_source(&self, _target: InputSourceTarget) -> Result<(), CmdFailure> {
            let mut state = self.inner.lock().unwrap();
            state
                .log
                .push((self.name.to_string(), "write_input_source"));
            state.input_source_writes.pop_front().unwrap_or_else(|| {
                Err(CmdFailure {
                    controller: self.name.to_string(),
                    error: "E_DISPLAY_IO: unsupported input-source write".to_string(),
                })
            })
        }

        fn panel_identity(&self) -> Option<String> {
            self.inner.lock().unwrap().panel_identity.clone()
        }

        fn wear_identity(&self) -> Option<String> {
            self.inner.lock().unwrap().wear_identity.clone()
        }

        fn claim_identity(&self) -> Option<String> {
            self.inner.lock().unwrap().claim_identity.clone()
        }
    }

    fn cmd_failure(name: &str, msg: &str) -> CmdFailure {
        CmdFailure {
            controller: name.to_string(),
            error: msg.to_string(),
        }
    }

    fn err(name: &str) -> CmdFailure {
        cmd_failure(name, &format!("{E_WAKE_FAILED}: scripted failure"))
    }

    fn executor_with(
        controllers: Vec<FakeController>,
        retry: RetrySettings,
    ) -> (Arc<DisplayExecutor>, Vec<FakeController>) {
        let boxed: Vec<Box<dyn DisplayController>> = controllers
            .iter()
            .cloned()
            .map(|c| Box::new(c) as Box<dyn DisplayController>)
            .collect();
        let exec = Arc::new(DisplayExecutor::new(
            DisplayId("test-display".into()),
            boxed,
            BlankMode::PowerOff,
            retry,
        ));
        (exec, controllers)
    }

    #[tokio::test(start_paused = true)]
    async fn last_power_on_returns_latest_across_chain() {
        let old = FakeController::new("old", vec![]);
        let new = FakeController::new("new", vec![]);
        let unsupported = FakeController::new("unsupported", vec![]);
        let now = tokio::time::Instant::now();
        old.inner.lock().unwrap().last_power_on = Some(now - Duration::from_secs(3));
        new.inner.lock().unwrap().last_power_on = Some(now);
        let (executor, _) = executor_with(
            vec![old, new, unsupported],
            RetrySettings {
                wake_retries: 0,
                wake_retry_backoff: Duration::ZERO,
            },
        );
        assert_eq!(executor.last_power_on(), Some(now));
    }

    #[allow(clippy::needless_pass_by_value)]
    fn executor_with_shared_owners(
        controllers: Vec<FakeController>,
        owners: Arc<BlankOwnerRegistry>,
        fingerprint: &str,
    ) -> Arc<DisplayExecutor> {
        let boxed: Vec<Box<dyn DisplayController>> = controllers
            .iter()
            .cloned()
            .map(|controller| Box::new(controller) as Box<dyn DisplayController>)
            .collect();
        Arc::new(DisplayExecutor::with_blank_owners(
            DisplayId("test-display".into()),
            boxed,
            BlankMode::PowerOff,
            default_retry(),
            owners,
            fingerprint.to_string(),
        ))
    }

    fn default_retry() -> RetrySettings {
        RetrySettings {
            wake_retries: 0,
            wake_retry_backoff: Duration::from_secs(1),
        }
    }

    // ── blank tests ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn blank_first_eligible_controller_wins() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let b = FakeController::new("B", vec![BlankMode::PowerOff]);
        a.push_blank_result(Ok(()));
        let (exec, handles) = executor_with(vec![a.clone(), b.clone()], default_retry());

        exec.blank(BlankMode::PowerOff).await.unwrap();

        assert_eq!(a.count_op("blank"), 1, "A called once");
        assert_eq!(b.count_op("blank"), 0, "B not called");
        assert_eq!(handles[0].count_op("blank"), 1);
        assert_eq!(handles[1].count_op("blank"), 0);
    }

    #[tokio::test]
    async fn blank_falls_through_on_error() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let b = FakeController::new("B", vec![BlankMode::PowerOff]);
        a.push_blank_result(Err(err("A")));
        let (exec, _) = executor_with(vec![a.clone(), b.clone()], default_retry());

        exec.blank(BlankMode::PowerOff).await.unwrap();

        assert_eq!(a.count_op("blank"), 1, "A tried");
        assert_eq!(b.count_op("blank"), 1, "B tried after A failed");
    }

    /// Issue #114 heal: a display dead at startup (probe failed, controller
    /// unavailable) must come back on the FIRST command after reattach via
    /// the executor's zero-available re-probe — not stay dead until a daemon
    /// restart.
    #[tokio::test]
    async fn blank_heals_dead_chain_via_reprobe() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        // Dead at startup: unavailable, like ddcci with matched_ident None.
        a.set_available(false);
        // The display has "reattached": the next (re)probe succeeds.
        a.set_probe_result(Ok(()));
        let (exec, _) = executor_with(vec![a.clone()], default_retry());

        exec.blank(BlankMode::PowerOff)
            .await
            .expect("first command after reattach must heal the chain via reprobe");

        assert_eq!(a.count_op("reprobe"), 1, "executor re-probed the chain");
        assert_eq!(a.count_op("blank"), 1, "blank ran after the heal");
    }

    /// The heal is bounded: when reprobe does NOT bring a controller back,
    /// the command fails after exactly one re-probe pass — no retry loop.
    #[tokio::test]
    async fn blank_reprobe_heal_is_bounded_when_still_dead() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        a.set_available(false);
        a.set_probe_result(Err(DormantError::DisplayIo {
            controller: "A".into(),
            detail: "still detached".into(),
        }));
        let (exec, _) = executor_with(vec![a.clone()], default_retry());

        exec.blank(BlankMode::PowerOff)
            .await
            .expect_err("still-dead chain must fail");

        assert_eq!(a.count_op("reprobe"), 1, "exactly one re-probe pass");
        assert_eq!(a.count_op("blank"), 0, "no blank on a dead chain");
    }

    /// Task 21 / issue #182: a re-attached display can come back with
    /// previously-OK controllers whose current I/O fails (cable just
    /// reconnected, controller's cached state stale). The reprobe must
    /// trigger even when `eligible_count > 0` — i.e. when every
    /// eligible controller I/O-failed — not only on `eligible_count == 0`.
    /// Without this, the daemon stays in the "blank succeeded" state from
    /// the previous lifecycle and the next presence flap hangs.
    #[tokio::test]
    async fn blank_reprobe_heals_when_eligible_controller_io_fails() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        // A is currently available (passed probe at startup), but its
        // blank I/O fails — cable just reconnected, controller's cached
        // state is stale.
        a.push_blank_result(Err(err("A")));
        // Reprobe heals A; A's blank then succeeds.
        a.set_probe_result(Ok(()));
        a.push_blank_result(Ok(()));
        let (exec, _) = executor_with(vec![a.clone()], default_retry());

        exec.blank(BlankMode::PowerOff)
            .await
            .expect("blank must heal when all eligible controllers I/O-failed");

        assert_eq!(
            a.count_op("reprobe"),
            1,
            "executor re-probed the chain after all eligible attempts failed"
        );
        assert_eq!(
            a.count_op("blank"),
            2,
            "blank ran twice (initial fail + post-reprobe success)"
        );

        let health = exec.controller_health();
        assert_eq!(health.len(), 1);
        assert!(
            health[0].healthy,
            "health reflects the post-reprobe success"
        );
        assert!(health[0].detail.is_none());
    }

    /// Task 21: bounding the heal — when reprobe brings nothing back,
    /// the command fails after exactly one reprobe pass even though
    /// every eligible controller was attempted. Catches the "infinite
    /// reprobe loop" failure mode.
    #[tokio::test]
    async fn blank_reprobe_is_bounded_when_eligible_chain_still_dead() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let b = FakeController::new("B", vec![BlankMode::PowerOff]);
        // Main round: both I/O-fail.
        a.push_blank_result(Err(err("A")));
        b.push_blank_result(Err(err("B")));
        // Reprobe: still fails for both (probe_result Err keeps the
        // controller in `available`, but the blank I/O still errors).
        a.push_blank_result(Err(err("A")));
        b.push_blank_result(Err(err("B")));
        a.set_probe_result(Err(DormantError::DisplayIo {
            controller: "A".into(),
            detail: "still detached".into(),
        }));
        b.set_probe_result(Err(DormantError::DisplayIo {
            controller: "B".into(),
            detail: "still detached".into(),
        }));
        let (exec, _) = executor_with(vec![a.clone(), b.clone()], default_retry());

        let res = exec
            .blank(BlankMode::PowerOff)
            .await
            .expect_err("still-dead chain must fail");

        assert_eq!(res.controller, "B", "last attempted controller");
        assert!(res.error.starts_with(E_BLANK_FAILED));
        // Each controller re-probed exactly once across the whole chain.
        assert_eq!(a.count_op("reprobe"), 1, "A re-probed exactly once");
        assert_eq!(b.count_op("reprobe"), 1, "B re-probed exactly once");
        // Main round + reprobe pass = 2 blanks per controller.
        assert_eq!(a.count_op("blank"), 2, "A blanked twice (main + reprobe)");
        assert_eq!(b.count_op("blank"), 2, "B blanked twice (main + reprobe)");
    }

    #[tokio::test]
    async fn blank_failure_reports_attempts_before_and_after_reprobe() {
        use std::sync::atomic::{AtomicU64, Ordering};
        use tracing::field::{Field, Visit};
        use tracing::span::{Attributes, Id, Record};
        use tracing::{Event, Metadata, Subscriber};

        struct Count(Arc<AtomicU64>);

        impl Visit for Count {
            fn record_u64(&mut self, field: &Field, value: u64) {
                if field.name() == "eligible" {
                    self.0.store(value, Ordering::Relaxed);
                }
            }

            fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
        }

        impl Subscriber for Count {
            fn enabled(&self, metadata: &Metadata<'_>) -> bool {
                metadata.fields().field("eligible").is_some()
            }

            fn event(&self, event: &Event<'_>) {
                event.record(&mut Self(Arc::clone(&self.0)));
            }

            fn new_span(&self, _: &Attributes<'_>) -> Id {
                Id::from_u64(1)
            }

            fn record(&self, _: &Id, _: &Record<'_>) {}
            fn record_follows_from(&self, _: &Id, _: &Id) {}
            fn enter(&self, _: &Id) {}
            fn exit(&self, _: &Id) {}
        }

        // Other tests can disable the event in the shared `tracing` cache.
        const CHILD: &str = "DORMANT_TEST_EXECUTOR_REPROBE_EVENT";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "executor::tests::blank_failure_reports_attempts_before_and_after_reprobe",
                    "--color",
                    "never",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("test result: ok. 1 passed;"),
                "isolated reprobe event test failed ({}): {stdout}\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }

        let controller = FakeController::new("ddcci", vec![BlankMode::PowerOff]);
        controller.push_blank_result(Err(err("ddcci")));
        controller.push_blank_result(Err(err("ddcci")));
        let (exec, _) = executor_with(vec![controller], default_retry());
        let count = Arc::new(AtomicU64::new(0));
        let _subscriber = tracing::subscriber::set_default(Count(Arc::clone(&count)));

        exec.blank(BlankMode::PowerOff).await.unwrap_err();

        assert_eq!(
            count.load(Ordering::Relaxed),
            2,
            "the failure event must count both the initial and recovery attempts"
        );
    }

    #[tokio::test]
    async fn blank_skips_unavailable_and_mode_mismatch() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let b = FakeController::new("B", vec![BlankMode::PowerOff]);
        a.set_available(false);
        // B supports PowerOff but we'll ask for BrightnessZero instead so
        // supported_modes filter kicks in.
        let (exec, _) = executor_with(vec![a.clone(), b.clone()], default_retry());

        let res = exec.blank(BlankMode::BrightnessZero).await.unwrap_err();
        assert_eq!(res.controller, "none-eligible");
        assert!(res.error.starts_with(E_BLANK_FAILED));
        assert_eq!(a.count_op("blank"), 0);
        assert_eq!(b.count_op("blank"), 0);
    }

    #[tokio::test]
    async fn blank_all_fail_returns_cmdfailure_with_last_controller() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let b = FakeController::new("B", vec![BlankMode::PowerOff]);
        // Main round: both fail. Reprobe pass: both fail again (Task 21
        // / issue #182 — the reprobe now triggers on a fully-failed
        // eligible chain, not just on zero eligible).
        a.push_blank_result(Err(err("A")));
        b.push_blank_result(Err(err("B")));
        a.push_blank_result(Err(err("A")));
        b.push_blank_result(Err(err("B")));
        let (exec, _) = executor_with(vec![a.clone(), b.clone()], default_retry());

        let res = exec.blank(BlankMode::PowerOff).await.unwrap_err();
        assert_eq!(res.controller, "B", "last attempted controller");
        assert!(res.error.starts_with(E_BLANK_FAILED));
        // Main round + reprobe pass = 2 blanks per controller.
        assert_eq!(a.count_op("blank"), 2);
        assert_eq!(b.count_op("blank"), 2);
    }

    // ── wake tests ────────────────────────────────────────────────────────

    #[tokio::test(start_paused = true)]
    async fn wake_retries_full_chain_per_round_with_backoff() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let b = FakeController::new("B", vec![BlankMode::PowerOff]);
        // Round 0: both fail. Round 1: B succeeds.
        a.push_wake_result(Err(err("A")));
        b.push_wake_result(Err(err("B")));
        a.push_wake_result(Err(err("A")));
        b.push_wake_result(Ok(()));

        let retry = RetrySettings {
            wake_retries: 1,
            wake_retry_backoff: Duration::from_secs(7),
        };
        let (exec, _) = executor_with(vec![a.clone(), b.clone()], retry);

        let start = tokio::time::Instant::now();
        exec.wake().await.unwrap();
        let elapsed = start.elapsed();

        // Round 0 (initial): A err, B err (2 calls).
        // Sleep backoff (round 0 multiplier = 1) → 7s.
        // Round 1 (retry): A err, B ok → return Ok (2 more calls).
        // Total: 4 wake calls. Elapsed == 1×backoff.
        assert_eq!(a.count_op("wake"), 2, "A tried in both rounds");
        assert_eq!(b.count_op("wake"), 2, "B tried in both rounds");
        assert_eq!(
            elapsed, retry.wake_retry_backoff,
            "elapsed should equal exactly one backoff sleep",
        );
    }

    #[tokio::test(start_paused = true)]
    async fn wake_exhausted_returns_err_after_initial_plus_n_rounds() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let b = FakeController::new("B", vec![BlankMode::PowerOff]);
        // 3 rounds + 1 on-demand re-probe = 4 attempts per controller.
        for _ in 0..8 {
            a.push_wake_result(Err(err("A")));
            b.push_wake_result(Err(err("B")));
        }

        let retry = RetrySettings {
            wake_retries: 2,
            wake_retry_backoff: Duration::from_millis(100),
        };
        let (exec, _) = executor_with(vec![a.clone(), b.clone()], retry);

        let res = exec.wake().await.unwrap_err();
        assert_eq!(res.controller, "exhausted");
        assert!(res.error.starts_with(E_WAKE_FAILED));

        // 3 rounds + 1 re-probe = 4 per controller.
        assert_eq!(a.count_op("wake"), 4);
        assert_eq!(b.count_op("wake"), 4);
    }

    #[tokio::test]
    async fn wake_mode_independent() {
        // B's supported_modes has zero overlap with PowerOff, but wake is
        // mode-independent and must still try B.
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let b = FakeController::new("B", vec![BlankMode::ScreenOffAudioOn]);
        a.push_wake_result(Err(err("A")));
        let (exec, _) = executor_with(vec![a.clone(), b.clone()], default_retry());

        exec.wake().await.unwrap();

        assert_eq!(a.count_op("wake"), 1, "A tried");
        assert_eq!(b.count_op("wake"), 1, "B tried despite zero mode overlap");
    }

    #[tokio::test(start_paused = true)]
    async fn blank_supersedes_inflight_wake() {
        // Both controllers always fail on wake — wake burst would otherwise
        // sleep the backoff between rounds.
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let b = FakeController::new("B", vec![BlankMode::PowerOff]);
        for _ in 0..10 {
            a.push_wake_result(Err(err("A")));
            b.push_wake_result(Err(err("B")));
        }
        // Blank should succeed on A.
        a.push_blank_result(Ok(()));

        let retry = RetrySettings {
            wake_retries: 5,
            wake_retry_backoff: Duration::from_secs(60),
        };
        let (exec, _) = executor_with(vec![a.clone(), b.clone()], retry);

        let exec_for_wake = Arc::clone(&exec);
        let wake_task = tokio::spawn(async move { exec_for_wake.wake().await });

        // Let wake task reach its between-round sleep before blank arrives.
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }

        // Issue blank — should cancel wake's token and proceed.
        let start = tokio::time::Instant::now();
        exec.blank(BlankMode::PowerOff).await.unwrap();
        let blank_elapsed = start.elapsed();
        assert!(
            blank_elapsed < Duration::from_secs(1),
            "blank should not be parked on the wake's long backoff; took {blank_elapsed:?}",
        );

        let wake_result = wake_task.await.unwrap();
        let err = wake_result.unwrap_err();
        assert_eq!(err.controller, "superseded");
        assert!(err.error.contains("superseded by blank"));
    }

    // ── misc ──────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn effective_modes_unions_chain() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff, BlankMode::ScreenOffAudioOn]);
        let b = FakeController::new("B", vec![BlankMode::BrightnessZero]);
        let c = FakeController::new(
            "C",
            vec![BlankMode::PowerOff], // duplicate, should be deduped
        );
        let (exec, _) = executor_with(vec![a, b, c], default_retry());

        let modes = exec.effective_modes();
        assert!(modes.contains(&BlankMode::PowerOff));
        assert!(modes.contains(&BlankMode::ScreenOffAudioOn));
        assert!(modes.contains(&BlankMode::BrightnessZero));
        assert_eq!(
            modes.len(),
            3,
            "PowerOff should appear exactly once (deduped across A and C)"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn probe_all_returns_per_controller_results_in_chain_order() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let b = FakeController::new("B", vec![BlankMode::PowerOff]);
        // We exercise probe_all by re-constructing a mutable executor.
        let boxed: Vec<Box<dyn DisplayController>> = vec![Box::new(a.clone()), Box::new(b.clone())];
        let mut exec = DisplayExecutor::new(
            DisplayId("probe-target".into()),
            boxed,
            BlankMode::PowerOff,
            default_retry(),
        );
        let results = exec.probe_all().await;
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].0, "A");
        assert_eq!(results[1].0, "B");
        assert!(results.iter().all(|(_, r)| r.is_ok()));
    }

    /// After `probe_all`, `controller_health()` contains one entry per
    /// controller with probe-failure detail.
    #[tokio::test(start_paused = true)]
    async fn probe_all_seeds_health_with_probe_results() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let b = FakeController::new("B", vec![BlankMode::PowerOff]);
        b.set_probe_result(Err(DormantError::DisplayIo {
            controller: "B".into(),
            detail: "no display found".into(),
        }));
        let boxed: Vec<Box<dyn DisplayController>> = vec![Box::new(a.clone()), Box::new(b.clone())];
        let mut exec = DisplayExecutor::new(
            DisplayId("probe-health".into()),
            boxed,
            BlankMode::PowerOff,
            default_retry(),
        );
        exec.probe_all().await;

        let health = exec.controller_health();
        assert_eq!(health.len(), 2);
        // Primary A: probe succeeded.
        assert_eq!(health[0].name, "A");
        assert!(matches!(health[0].role, ControllerRole::Primary));
        assert!(health[0].healthy);
        assert!(health[0].detail.is_none());
        // Fallback B: probe failed.
        assert_eq!(health[1].name, "B");
        assert!(matches!(health[1].role, ControllerRole::Fallback));
        assert!(!health[1].healthy);
        assert!(
            health[1]
                .detail
                .as_deref()
                .is_some_and(|d| d.contains("no display found"))
        );
    }

    // ── Should 2 — mid-round supersede ────────────────────────────────────

    #[tokio::test(start_paused = true)]
    async fn supersede_cancels_wake_mid_round_before_second_controller() {
        // A's wake takes 100ms virtual then errors; B's wake would succeed
        // if reached. Without the mid-round supersede check, A would run,
        // then B would run (and return Ok) — but the spec says a blank that
        // arrives during the round must short-circuit the burst.
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let b = FakeController::new("B", vec![BlankMode::PowerOff]);
        a.set_wake_delay(Duration::from_millis(100));
        a.push_wake_result(Err(err("A")));
        // B would succeed if reached — no script needed (default Ok).

        let retry = RetrySettings {
            wake_retries: 0,
            wake_retry_backoff: Duration::from_secs(60),
        };
        let (exec, _) = executor_with(vec![a.clone(), b.clone()], retry);

        let exec_for_wake = Arc::clone(&exec);
        let wake_task = tokio::spawn(async move { exec_for_wake.wake().await });

        // Yield repeatedly to let the wake task reach A.wake's sleep. The
        // current-thread runtime parks wake on its 100ms virtual sleep;
        // each yield_now gives wake another chance to progress until it
        // parks again.
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }

        // Blank arrives mid-round — must cancel wake's token. A is
        // currently parked; B has not yet been called.
        exec.blank(BlankMode::PowerOff).await.unwrap();

        let result = wake_task.await.unwrap();
        let err = result.unwrap_err();
        assert_eq!(err.controller, "superseded");
        assert!(err.error.contains("superseded by blank"));

        assert_eq!(a.count_op("wake"), 1, "A's wake ran once (was in-flight)");
        assert_eq!(
            b.count_op("wake"),
            0,
            "B was skipped by mid-round supersede"
        );
    }

    // ── Should 3 — backoff doubles per round ──────────────────────────────

    #[tokio::test(start_paused = true)]
    async fn wake_backoff_doubles_per_round() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let b = FakeController::new("B", vec![BlankMode::PowerOff]);
        let c = FakeController::new("C", vec![BlankMode::PowerOff]);
        // 4 rounds + 1 on-demand re-probe = 5 attempts per controller × 3 = 15.
        for _ in 0..15 {
            a.push_wake_result(Err(err("A")));
            b.push_wake_result(Err(err("B")));
            c.push_wake_result(Err(err("C")));
        }

        let base = Duration::from_millis(50);
        let retry = RetrySettings {
            wake_retries: 3,
            wake_retry_backoff: base,
        };
        let (exec, _) = executor_with(vec![a.clone(), b.clone(), c.clone()], retry);

        let start = tokio::time::Instant::now();
        let res = exec.wake().await;
        let elapsed = start.elapsed();

        let err = res.unwrap_err();
        assert_eq!(err.controller, "exhausted");

        // 4 rounds + 1 re-probe = 5 attempts per controller.
        assert_eq!(a.count_op("wake"), 5);
        assert_eq!(b.count_op("wake"), 5);
        assert_eq!(c.count_op("wake"), 5);

        // Backoff doublings between rounds 0→1, 1→2, 2→3: 1+2+4 = 7×base.
        // This assertion distinguishes 2^round from (round+1) (the latter
        // would yield 1+2+3 = 6×base) and from a constant (4×base).
        assert_eq!(
            elapsed,
            base * 7,
            "backoff must double per round: 1+2+4 = 7×base",
        );
    }

    // ── Should 4 — empty-chain wake short-circuits ─────────────────────────

    #[tokio::test(start_paused = true)]
    async fn wake_empty_chain_errs_without_sleeping() {
        // Empty chain + a huge wake_retry_backoff: if the executor entered
        // its retry loop and slept even once, this test would burn real
        // time or virtual time. The short-circuit guarantees zero.
        let (exec, _) = executor_with(
            vec![],
            RetrySettings {
                wake_retries: 3,
                wake_retry_backoff: Duration::from_secs(3600),
            },
        );

        let start = tokio::time::Instant::now();
        let res = exec.wake().await;
        let elapsed = start.elapsed();

        let err = res.unwrap_err();
        assert_eq!(err.controller, "none-eligible");
        assert!(err.error.starts_with(E_WAKE_FAILED));
        assert_eq!(
            elapsed,
            Duration::ZERO,
            "empty-chain wake must not enter the retry loop",
        );
    }

    // ── controller_health ──────────────────────────────────────────────────

    #[tokio::test]
    async fn health_records_each_controller_primary_fail_fallback_ok() {
        let primary = FakeController::new("ddcci", vec![BlankMode::PowerOff]);
        let fallback = FakeController::new("kwin-dpms", vec![BlankMode::PowerOff]);
        // Primary fails, fallback succeeds.
        primary.push_blank_result(Err(err("ddcci")));
        let (exec, _) = executor_with(vec![primary.clone(), fallback.clone()], default_retry());

        exec.blank(BlankMode::PowerOff).await.unwrap();

        let health: Vec<ControllerHealth> = exec.controller_health();
        assert_eq!(health.len(), 2, "both controllers recorded");
        assert_eq!(health[0].name, "ddcci");
        assert_eq!(health[0].role, ControllerRole::Primary);
        assert!(!health[0].healthy, "primary failed");
        assert!(health[0].detail.is_some(), "failure detail recorded");
        assert_eq!(health[1].name, "kwin-dpms");
        assert_eq!(health[1].role, ControllerRole::Fallback);
        assert!(health[1].healthy, "fallback succeeded");
    }

    #[tokio::test]
    async fn wake_health_labels_primary_and_fallback_in_chain_order() {
        let primary = FakeController::new("primary", vec![BlankMode::PowerOff]);
        primary.push_wake_result(Err(err("primary")));
        let fallback = FakeController::new("fallback", vec![BlankMode::PowerOff]);
        let (exec, _) = executor_with(vec![primary, fallback], default_retry());

        exec.wake().await.unwrap();

        let health = exec.controller_health();
        assert_eq!(health[0].role, ControllerRole::Primary, "first wake slot");
        assert_eq!(health[1].role, ControllerRole::Fallback, "second wake slot");
    }

    // ── Must-2a: one health slot per controller across wake retries ─────────

    #[tokio::test(start_paused = true)]
    async fn health_no_duplicate_rows_on_wake_retry() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let b = FakeController::new("B", vec![BlankMode::PowerOff]);
        // Both always fail — enough for 3 rounds × 2 controllers = 6 calls.
        for _ in 0..6 {
            a.push_wake_result(Err(err("A")));
            b.push_wake_result(Err(err("B")));
        }
        let retry = RetrySettings {
            wake_retries: 2,
            wake_retry_backoff: Duration::from_millis(10),
        };
        let (exec, _) = executor_with(vec![a.clone(), b.clone()], retry);

        let res = exec.wake().await;
        assert!(res.is_err(), "wake burst exhausts");

        let health = exec.controller_health();
        assert_eq!(
            health.len(),
            2,
            "exactly 2 slots — no duplicates per retry round"
        );
        assert_eq!(health[0].name, "A");
        assert_eq!(health[1].name, "B");
        assert!(!health[0].healthy);
        assert!(!health[1].healthy);
    }

    // ── Must-2b: unavailable primary + successful fallback shows both ───────

    #[tokio::test]
    async fn health_shows_unavailable_primary_and_successful_fallback() {
        let primary = FakeController::new("ddcci", vec![BlankMode::PowerOff]);
        let fallback = FakeController::new("kwin-dpms", vec![BlankMode::PowerOff]);
        primary.set_available(false);
        let (exec, _) = executor_with(vec![primary.clone(), fallback.clone()], default_retry());

        exec.blank(BlankMode::PowerOff).await.unwrap();

        let health = exec.controller_health();
        assert_eq!(health.len(), 2, "both controllers represented");
        assert_eq!(health[0].name, "ddcci");
        assert_eq!(health[0].role, ControllerRole::Primary);
        assert!(!health[0].healthy, "primary unavailable");
        assert!(
            health[0]
                .detail
                .as_ref()
                .is_some_and(|d| d.contains("unavailable")),
            "detail explains unavailability"
        );
        assert_eq!(health[1].name, "kwin-dpms");
        assert_eq!(health[1].role, ControllerRole::Fallback);
        assert!(health[1].healthy, "fallback succeeded");
    }

    // ── Must 1: superseded wake success does NOT overwrite blank health ─────

    #[tokio::test(start_paused = true)]
    async fn superseded_wake_success_preserves_blank_health() {
        // A delayed wake that would succeed, but gets superseded by a blank.
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        // Wake will delay 100ms then succeed.
        a.set_wake_delay(Duration::from_millis(100));
        // Blank will succeed immediately on A.
        a.push_blank_result(Ok(()));
        let retry = RetrySettings {
            wake_retries: 0,
            wake_retry_backoff: Duration::from_secs(1),
        };
        let (exec, _) = executor_with(vec![a.clone()], retry);

        // Start a delayed wake.
        let exec_wake = Arc::clone(&exec);
        let wake_task = tokio::spawn(async move { exec_wake.wake().await });

        // Yield repeatedly until wake task reaches its 100ms sleep.
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }

        // Issue blank — cancels wake's token, then blank succeeds.
        exec.blank(BlankMode::PowerOff).await.unwrap();

        // Wake task result: must be the superseded failure (Must 1).
        let wake_result = wake_task.await.unwrap();
        let err = wake_result.unwrap_err();
        assert_eq!(err.controller, "superseded");
        assert!(err.error.contains("superseded by blank"));

        // Health must reflect the BLANK result, not the wake (Must 1).
        let health = exec.controller_health();
        assert_eq!(health.len(), 1);
        assert!(health[0].healthy, "blank succeeded on A");
        assert_eq!(health[0].detail, None);
    }

    // ── T5: read_usage_hours chain-walk (test 2) ─────────────────────────────

    #[tokio::test]
    async fn read_usage_hours_chain_walk_primary_none_fallback_some() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let b = FakeController::new("B", vec![BlankMode::PowerOff]);
        // A has no usage-hours readback (default None, mirroring a
        // `kwin-dpms`/`command` primary); B does (mirroring a `ddcci`
        // fallback).
        b.set_usage_hours(Some(966));
        let (exec, _) = executor_with(vec![a, b], default_retry());

        assert_eq!(
            exec.read_usage_hours().await,
            Some(966),
            "chain-walk must fall through A's None to B's Some(966)"
        );
    }

    #[tokio::test]
    async fn read_usage_hours_none_when_no_controller_reports_it() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let (exec, _) = executor_with(vec![a], default_retry());
        assert_eq!(exec.read_usage_hours().await, None);
    }

    #[tokio::test]
    async fn power_on_chain_walk_reaches_ddcci_after_gamma() {
        let gamma = FakeController::new("macos-gamma-black", vec![BlankMode::BrightnessZero]);
        let ddcci = FakeController::new("ddcci", vec![BlankMode::PowerOff]);
        ddcci.inner.lock().unwrap().power_checks.push_back(Ok(true));
        let (executor, _) = executor_with(vec![gamma.clone(), ddcci.clone()], default_retry());
        assert_eq!(executor.ensure_powered_on().await, Ok(true));
        assert_eq!(gamma.count_op("ensure_powered_on"), 1);
        assert_eq!(ddcci.count_op("ensure_powered_on"), 1);
    }

    #[tokio::test]
    async fn input_source_chain_walks_to_reader() {
        let no_readback = FakeController::new("no-readback", vec![BlankMode::PowerOff]);
        let reader = FakeController::new("reader", vec![BlankMode::PowerOff]);
        reader.push_input_source(Ok(Some(0x11)));
        let (executor, _) = executor_with(vec![no_readback, reader], default_retry());

        assert_eq!(executor.read_input_source_sampled().await, Ok(Some(0x11)));
    }

    #[tokio::test]
    async fn command_input_source_chain_walks_to_reader_at_command_priority() {
        let first = FakeController::new("no-readback", vec![]);
        let second = FakeController::new("reader", vec![]);
        second.inner.lock().unwrap().command_input_source = Some(17);
        second.push_input_source(Ok(Some(19)));
        let (exec, _) = executor_with(vec![first, second], default_retry());

        assert_eq!(
            exec.read_input_source().await.unwrap(),
            Some(17),
            "command-priority readback must return the fallback controller's input"
        );
    }

    #[tokio::test]
    async fn input_source_chain_returns_reader_error() {
        let reader = FakeController::new("reader", vec![BlankMode::PowerOff]);
        reader.push_input_source(Err("read failed".into()));
        let (executor, _) = executor_with(vec![reader], default_retry());

        assert_eq!(
            executor.read_input_source_sampled().await,
            Err("read failed".into())
        );
    }

    #[tokio::test]
    async fn input_source_chain_walks_past_reader_error_to_success() {
        let failing_reader = FakeController::new("failing-reader", vec![BlankMode::PowerOff]);
        failing_reader.push_input_source(Err("read failed".into()));
        let reader = FakeController::new("reader", vec![BlankMode::PowerOff]);
        reader.push_input_source(Ok(Some(0x11)));
        let (executor, _) = executor_with(vec![failing_reader, reader], default_retry());

        assert_eq!(executor.read_input_source_sampled().await, Ok(Some(0x11)));
    }

    #[tokio::test]
    async fn write_input_source_skips_unsupported_controller_for_first_writer() {
        let unsupported = FakeController::new("unsupported", vec![]);
        let writer = FakeController::new("writer", vec![]);
        writer.push_input_source_write(Ok(()));
        let (executor, handles) = executor_with(vec![unsupported, writer], default_retry());

        assert_eq!(
            executor
                .write_input_source(InputSourceTarget {
                    write_code: 0x12,
                    expected_readback: dormant_core::traits::InputSourceReadback::Exact(0x12),
                })
                .await,
            Ok(())
        );
        assert_eq!(handles[0].count_op("write_input_source"), 1);
        assert_eq!(handles[1].count_op("write_input_source"), 1);
    }

    #[tokio::test]
    async fn failed_input_write_does_not_call_the_next_writer() {
        let first = FakeController::new("first", vec![]);
        first.push_input_source_write(Err(err("first")));
        let next = FakeController::new("next", vec![]);
        next.push_input_source_write(Ok(()));
        let (executor, _) = executor_with(vec![first, next.clone()], default_retry());

        let failure = executor
            .write_input_source(InputSourceTarget {
                write_code: 0x12,
                expected_readback: dormant_core::traits::InputSourceReadback::Exact(0x12),
            })
            .await
            .expect_err("a writer's I/O failure must stop the chain");

        assert_eq!(failure.controller, "first");
        assert_eq!(next.count_op("write_input_source"), 0);
    }

    #[tokio::test]
    async fn reprobe_attempts_the_whole_chain_and_returns_the_last_error() {
        let first = FakeController::new("first", vec![]);
        let last = FakeController::new("last", vec![]);
        first.set_probe_result(Err(DormantError::DisplayIo {
            controller: "first".into(),
            detail: "first failure".into(),
        }));
        last.set_probe_result(Err(DormantError::DisplayIo {
            controller: "last".into(),
            detail: "last failure".into(),
        }));
        let (exec, _) = executor_with(vec![first.clone(), last.clone()], default_retry());

        let error = exec
            .reprobe()
            .await
            .expect_err("a reprobe with no successful controller must fail");
        assert!(
            error.contains("last failure"),
            "expected last failure: {error}"
        );
        assert_eq!(first.count_op("reprobe"), 1);
        assert_eq!(last.count_op("reprobe"), 1);
    }

    // ── T7 fix M1: panel_identity chain-walk ─────────────────────────────────

    #[tokio::test]
    async fn panel_identity_chain_walk_primary_none_fallback_some() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let b = FakeController::new("B", vec![BlankMode::PowerOff]);
        // A has no panel identity (default None, mirroring a
        // `kwin-dpms`/`command` primary); B does (mirroring a `ddcci`
        // fallback that resolved its canonical key during probe).
        b.set_panel_identity(Some("i2c-dev:56 DEL DELL U2723QE".into()));
        let (exec, _) = executor_with(vec![a, b], default_retry());

        assert_eq!(
            exec.panel_identity().as_deref(),
            Some("i2c-dev:56 DEL DELL U2723QE"),
            "chain-walk must fall through A's None to B's Some(..)"
        );
    }

    #[tokio::test]
    async fn panel_identity_none_when_no_controller_reports_it() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let (exec, _) = executor_with(vec![a], default_retry());
        assert_eq!(exec.panel_identity(), None);
    }

    #[tokio::test]
    async fn wear_identity_chain_is_distinct_from_bus_identity() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let b = FakeController::new("B", vec![BlankMode::PowerOff]);
        b.set_panel_identity(Some("i2c-dev:22800 AOC AG326UZD".into()));
        b.inner.lock().unwrap().wear_identity = Some("AOC:AG326UZD:serial".into());
        let (exec, _) = executor_with(vec![a, b], default_retry());
        assert_eq!(exec.wear_identity().as_deref(), Some("AOC:AG326UZD:serial"));
        assert_eq!(
            exec.panel_identity().as_deref(),
            Some("i2c-dev:22800 AOC AG326UZD")
        );
    }

    // ── F5: claim_identity chain-walk ───────────────────────────────────────

    #[tokio::test]
    async fn claim_identity_chain_walk_primary_none_fallback_some() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let b = FakeController::new("B", vec![BlankMode::PowerOff]);
        // A has no claim identity (default None, mirroring a
        // `kwin-dpms`/`command` primary); B does (mirroring a `ddcci`
        // fallback that derived its EDID identity during probe).
        b.set_claim_identity(Some("AOC:AG326UZD:ABC123".into()));
        let (exec, _) = executor_with(vec![a, b], default_retry());

        assert_eq!(
            exec.claim_identity().as_deref(),
            Some("AOC:AG326UZD:ABC123"),
            "chain-walk must fall through A's None to B's Some(..)"
        );
    }

    #[tokio::test]
    async fn claim_identity_none_when_no_controller_reports_it() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let (exec, _) = executor_with(vec![a], default_retry());
        assert_eq!(exec.claim_identity(), None);
    }

    // ── Task 3: owner-first wake (RED-first probe; assertions extended post-impl) ──

    #[tokio::test]
    async fn wake_prefers_the_controller_that_successfully_blanked() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let b = FakeController::new("B", vec![BlankMode::PowerOff]);
        a.set_available(false);
        b.push_blank_result(Ok(()));
        let (exec, _) = executor_with(vec![a.clone(), b.clone()], default_retry());

        exec.blank(BlankMode::PowerOff).await.unwrap();
        assert_eq!(
            exec.blank_owner_for_test(),
            Some(1),
            "B (chain index 1) becomes owner after the successful blank"
        );

        a.set_available(true);
        exec.wake().await.unwrap();

        assert_eq!(b.count_op("wake"), 1, "B (owner) tried first");
        assert_eq!(a.count_op("wake"), 0, "A not tried since owner B succeeded");
        assert_eq!(
            exec.blank_owner_for_test(),
            None,
            "owner cleared once its own wake succeeds"
        );
    }

    #[tokio::test]
    async fn emergency_wake_once_uses_the_same_owner_first_order() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let b = FakeController::new("B", vec![BlankMode::PowerOff]);
        a.set_available(false);
        b.push_blank_result(Ok(()));
        let (exec, _) = executor_with(vec![a.clone(), b.clone()], default_retry());

        exec.blank(BlankMode::PowerOff).await.unwrap();
        assert_eq!(
            exec.blank_owner_for_test(),
            Some(1),
            "B (chain index 1) becomes owner after the successful blank"
        );

        a.set_available(true);
        exec.wake_once().await.unwrap();

        assert_eq!(b.count_op("wake"), 1, "B (owner) tried first");
        assert_eq!(a.count_op("wake"), 0, "A not tried since owner B succeeded");
        assert_eq!(
            exec.blank_owner_for_test(),
            None,
            "owner cleared once its own wake succeeds"
        );
    }

    #[tokio::test]
    async fn failed_new_blank_does_not_erase_the_previous_owner() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let (exec, _) = executor_with(vec![a.clone()], default_retry());

        exec.blank(BlankMode::PowerOff).await.unwrap();
        assert_eq!(
            exec.blank_owner_for_test(),
            Some(0),
            "sole controller becomes owner after a successful blank"
        );

        // Main round + reprobe pass = 2 failures (Task 21 / issue #182
        // — the reprobe now triggers on a fully-failed eligible chain,
        // not just on zero eligible, so both A's main attempt and its
        // reprobe attempt must fail for the blank to bust).
        a.push_blank_result(Err(err("A")));
        a.push_blank_result(Err(err("A")));
        let res = exec.blank(BlankMode::PowerOff).await;
        assert!(res.is_err(), "second blank fails (all controllers erred)");
        assert_eq!(
            exec.blank_owner_for_test(),
            Some(0),
            "an all-failed blank must not erase the prior owner"
        );
    }

    #[tokio::test]
    async fn single_controller_chain_keeps_one_attempt_per_round() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let (exec, _) = executor_with(vec![a.clone()], default_retry());

        exec.blank(BlankMode::PowerOff).await.unwrap();
        exec.wake().await.unwrap();

        assert_eq!(
            a.count_op("blank"),
            1,
            "blank calls unchanged by owner-first logic"
        );
        assert_eq!(
            a.count_op("wake"),
            1,
            "wake calls unchanged by owner-first logic"
        );
    }

    // ── Task 3 fix-round Must 1: owner bypasses is_available() ──────────────

    #[tokio::test]
    async fn wake_attempts_unavailable_owner_first() {
        // a: available, blank ok, wake ok. b: available, blank ok, wake ok.
        // a's blank fails (one-shot script) so b becomes the blank owner.
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let b = FakeController::new("B", vec![BlankMode::PowerOff]);
        a.push_blank_result(Err(err("A")));
        let (exec, _) = executor_with(vec![a.clone(), b.clone()], default_retry());

        exec.blank(BlankMode::PowerOff).await.unwrap();
        assert_eq!(
            exec.blank_owner_for_test(),
            Some(1),
            "B (chain index 1) becomes owner after the successful blank"
        );

        // Owner goes unavailable before wake — ownership must still win
        // over the `is_available()` gate.
        b.set_available(false);

        exec.wake().await.unwrap();

        assert_eq!(
            b.count_op("wake"),
            1,
            "owner B tried despite being unavailable"
        );
        assert_eq!(a.count_op("wake"), 0, "A not tried since owner B succeeded");
        assert_eq!(
            exec.blank_owner_for_test(),
            None,
            "owner cleared once its own wake succeeds"
        );
    }

    #[tokio::test]
    async fn wake_once_attempts_unavailable_owner_first() {
        // Same scenario as `wake_attempts_unavailable_owner_first` but
        // through the single-attempt `wake_once()` path.
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let b = FakeController::new("B", vec![BlankMode::PowerOff]);
        a.push_blank_result(Err(err("A")));
        let (exec, _) = executor_with(vec![a.clone(), b.clone()], default_retry());

        exec.blank(BlankMode::PowerOff).await.unwrap();
        assert_eq!(
            exec.blank_owner_for_test(),
            Some(1),
            "B (chain index 1) becomes owner after the successful blank"
        );

        b.set_available(false);

        exec.wake_once().await.unwrap();

        assert_eq!(
            b.count_op("wake"),
            1,
            "owner B tried despite being unavailable"
        );
        assert_eq!(a.count_op("wake"), 0, "A not tried since owner B succeeded");
        assert_eq!(
            exec.blank_owner_for_test(),
            None,
            "owner cleared once its own wake succeeds"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn wake_once_superseded_by_blank_preserves_new_owner() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let b = FakeController::new("B", vec![BlankMode::PowerOff]);
        let (exec, _) = executor_with(vec![a.clone(), b.clone()], default_retry());

        exec.blank(BlankMode::PowerOff).await.unwrap();
        assert_eq!(exec.blank_owner_for_test(), Some(0));

        a.set_wake_delay(Duration::from_millis(100));
        let waking = Arc::clone(&exec);
        let wake_task = tokio::spawn(async move { waking.wake_once().await });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }

        a.set_available(false);
        exec.blank(BlankMode::PowerOff).await.unwrap();
        assert_eq!(exec.blank_owner_for_test(), Some(1));

        let err = wake_task.await.unwrap().unwrap_err();
        assert_eq!(err.controller, "superseded");
        assert!(err.error.contains("superseded by blank"));
        assert_eq!(exec.blank_owner_for_test(), Some(1));
        assert_eq!(b.count_op("wake"), 0);
    }

    async fn supersede_during_availability(
        gate: &AvailabilityGate,
        stale: impl Future<Output = Result<(), CmdFailure>>,
        superseding: impl Future<Output = Result<(), CmdFailure>>,
    ) -> Result<(), CmdFailure> {
        let finish_superseding = async {
            gate.entered.notified().await;
            superseding.await.unwrap();
            gate.release.notify_one();
        };
        let (stale_result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(stale, finish_superseding)
        })
        .await
        .expect("superseding request must finish before releasing the old availability check");
        stale_result
    }

    #[tokio::test(start_paused = true)]
    async fn blank_during_wake_availability_prevents_stale_wake() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let gate = a.pause_availability_after(0);
        let (exec, _) = executor_with(vec![a.clone()], default_retry());

        let result =
            supersede_during_availability(&gate, exec.wake(), exec.blank(BlankMode::PowerOff))
                .await;
        assert_eq!(a.count_op("wake"), 0, "must not call the stale wake");
        assert_eq!(result.unwrap_err().controller, "superseded");
    }

    #[tokio::test(start_paused = true)]
    async fn blank_during_wake_once_availability_prevents_stale_wake() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let gate = a.pause_availability_after(0);
        let (exec, _) = executor_with(vec![a.clone()], default_retry());

        let result =
            supersede_during_availability(&gate, exec.wake_once(), exec.blank(BlankMode::PowerOff))
                .await;
        assert_eq!(a.count_op("wake"), 0, "must not call the stale wake_once");
        assert_eq!(result.unwrap_err().controller, "superseded");
    }

    async fn check_wake_reprobe_supersession(single_attempt: bool, cancel_on_last: bool) {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let b = FakeController::new("B", vec![BlankMode::PowerOff]);
        a.set_available(false);
        b.set_available(false);
        let gate = if cancel_on_last { &b } else { &a }.pause_availability_after(1);
        let retry = RetrySettings {
            wake_retries: 0,
            ..default_retry()
        };
        let (exec, _) = executor_with(vec![a.clone(), b.clone()], retry);

        let wake = async {
            if single_attempt {
                exec.wake_once().await
            } else {
                exec.wake().await
            }
        };
        let supersede = async {
            exec.rotate_supersede();
            Ok(())
        };
        let result = supersede_during_availability(&gate, wake, supersede).await;
        assert_eq!(a.count_op("reprobe"), 1);
        assert_eq!(
            b.count_op("reprobe"),
            usize::from(cancel_on_last),
            "a superseded wake must not reprobe the next controller"
        );
        assert_eq!(
            result.unwrap_err().controller,
            "superseded",
            "a superseded wake must not report exhaustion"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn superseded_wake_skips_next_reprobe() {
        check_wake_reprobe_supersession(false, false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn superseded_wake_once_skips_next_reprobe() {
        check_wake_reprobe_supersession(true, false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn superseded_wake_after_last_reprobe_does_not_report_exhaustion() {
        check_wake_reprobe_supersession(false, true).await;
    }

    #[tokio::test(start_paused = true)]
    async fn superseded_wake_once_after_last_reprobe_does_not_report_exhaustion() {
        check_wake_reprobe_supersession(true, true).await;
    }

    #[tokio::test(start_paused = true)]
    async fn wake_during_blank_availability_prevents_stale_blank() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let gate = a.pause_availability_after(0);
        let (exec, _) = executor_with(vec![a.clone()], default_retry());

        let result =
            supersede_during_availability(&gate, exec.blank(BlankMode::PowerOff), exec.wake())
                .await;
        assert_eq!(a.count_op("blank"), 0, "must not call the stale blank");
        assert_eq!(result.unwrap_err().controller, "superseded");
    }

    #[tokio::test(start_paused = true)]
    async fn wake_during_blank_reprobe_availability_prevents_stale_blank() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        a.set_available(false);
        a.set_probe_result(Ok(()));
        let gate = a.pause_availability_after(1);
        let (exec, _) = executor_with(vec![a.clone()], default_retry());

        let result =
            supersede_during_availability(&gate, exec.blank(BlankMode::PowerOff), exec.wake())
                .await;
        assert_eq!(
            a.count_op("blank"),
            0,
            "must not call the stale reprobe blank"
        );
        assert_eq!(result.unwrap_err().controller, "superseded");
    }

    // ── Task 3 fix-round Must 1: owner cleared after reprobe-heal wake ───────

    #[tokio::test]
    async fn wake_reprobe_heal_clears_owner_when_owner_succeeds() {
        // A (index 0) is owner (A blank succeeds; B blank fails).
        // A.wake() fails in the main round; B.wake() fails.
        // Reprobe heals A (set_probe_result Ok); A.wake() succeeds.
        // Owner (A) must be cleared after this.
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let b = FakeController::new("B", vec![BlankMode::PowerOff]);
        // B fails blank → owner stays A (index 0).
        b.push_blank_result(Err(err("B")));
        let (exec, _) = executor_with(vec![a.clone(), b.clone()], default_retry());

        exec.blank(BlankMode::PowerOff).await.unwrap();
        assert_eq!(
            exec.blank_owner_for_test(),
            Some(0),
            "A (index 0) is owner after A succeeds blank"
        );

        // Main round: A fails wake, B fails wake.
        a.push_wake_result(Err(err("A")));
        b.push_wake_result(Err(err("B")));
        // Reprobe: A heals (probe_result Ok); A.wake() succeeds.
        a.set_probe_result(Ok(()));
        a.push_wake_result(Ok(()));

        exec.wake().await.unwrap();

        assert_eq!(
            exec.blank_owner_for_test(),
            None,
            "owner cleared after owner's wake succeeds in reprobe-heal"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn wake_reprobe_superseded_before_controller_call_does_not_wake() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        a.set_available(false);
        a.set_probe_result(Ok(()));
        let retry = RetrySettings {
            wake_retries: 0,
            wake_retry_backoff: Duration::from_secs(1),
        };
        let (exec, _) = executor_with(vec![a.clone()], retry);

        let reprobe_entered = a.reprobe_entered();
        let entered = tokio::spawn(async move { reprobe_entered.notified().await });
        let waking = Arc::clone(&exec);
        let wake_task = tokio::spawn(async move { waking.wake().await });
        entered.await.unwrap();

        exec.blank(BlankMode::PowerOff).await.unwrap();

        let err = wake_task.await.unwrap().unwrap_err();
        assert_eq!(err.controller, "superseded");
        assert_eq!(a.count_op("wake"), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn wake_once_reprobe_superseded_before_controller_call_does_not_wake() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        a.set_available(false);
        a.set_probe_result(Ok(()));
        let (exec, _) = executor_with(vec![a.clone()], default_retry());

        let reprobe_entered = a.reprobe_entered();
        let entered = tokio::spawn(async move { reprobe_entered.notified().await });
        let waking = Arc::clone(&exec);
        let wake_task = tokio::spawn(async move { waking.wake_once().await });
        entered.await.unwrap();

        exec.blank(BlankMode::PowerOff).await.unwrap();

        let err = wake_task.await.unwrap().unwrap_err();
        assert_eq!(err.controller, "superseded");
        assert_eq!(a.count_op("wake"), 0);
    }

    #[tokio::test]
    async fn wake_reprobe_retries_only_the_owner_if_both_controllers_are_unavailable() {
        for single_pass in [false, true] {
            let other = FakeController::new("other", vec![BlankMode::PowerOff]);
            other.set_available(false);
            let owner = FakeController::new("owner", vec![BlankMode::PowerOff]);
            let (exec, _) = executor_with(vec![other.clone(), owner.clone()], default_retry());
            exec.blank(BlankMode::PowerOff).await.unwrap();
            owner.set_available(false);
            owner.push_wake_result(Err(err("owner")));

            let result = if single_pass {
                exec.wake_once().await
            } else {
                exec.wake().await
            };
            result.expect("the unavailable owner must still be able to wake after reprobe");
            assert_eq!(
                other.count_op("wake"),
                0,
                "reprobe must not wake an unavailable non-owner (single_pass={single_pass})"
            );
            assert_eq!(owner.count_op("wake"), 2);
            assert_eq!(exec.blank_owner_for_test(), None);
        }
    }

    #[tokio::test]
    async fn wake_once_reprobe_heal_clears_owner_when_owner_succeeds() {
        // Same scenario through wake_once().
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let b = FakeController::new("B", vec![BlankMode::PowerOff]);
        b.push_blank_result(Err(err("B")));
        let (exec, _) = executor_with(vec![a.clone(), b.clone()], default_retry());

        exec.blank(BlankMode::PowerOff).await.unwrap();
        assert_eq!(exec.blank_owner_for_test(), Some(0));

        a.push_wake_result(Err(err("A")));
        b.push_wake_result(Err(err("B")));
        a.set_probe_result(Ok(()));
        a.push_wake_result(Ok(()));

        exec.wake_once().await.unwrap();

        assert_eq!(
            exec.blank_owner_for_test(),
            None,
            "owner cleared after owner's wake_once succeeds in reprobe-heal"
        );
    }

    // ── Task 3 fix-round Must 1 (negative): non-owner success INSIDE the
    // reprobe-heal loop must not clear ownership. The main-loop equivalent is
    // covered by `wake_retains_owner_when_owner_wake_fails_and_fallback_succeeds`;
    // these two drive execution into the reprobe loop itself (every controller
    // fails the main round) before the non-owner succeeds.

    #[tokio::test]
    async fn wake_reprobe_heal_keeps_owner_when_non_owner_succeeds() {
        // A blanks successfully → owner = A (index 0). Wake: A (owner) fails
        // the main round AND the reprobe attempt; B fails the main round,
        // then succeeds inside the reprobe-heal loop (scripted Err consumed,
        // default Ok). Owner must stay A.
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let b = FakeController::new("B", vec![BlankMode::PowerOff]);
        let (exec, _) = executor_with(vec![a.clone(), b.clone()], default_retry());

        exec.blank(BlankMode::PowerOff).await.unwrap();
        assert_eq!(
            exec.blank_owner_for_test(),
            Some(0),
            "A (index 0) is owner after A succeeds blank"
        );

        // default_retry has wake_retries: 0 → one main round. Script both
        // controllers to fail it so the burst exhausts and the reprobe loop
        // runs; A fails again there, B's queue is empty → default Ok.
        a.push_wake_result(Err(err("A")));
        a.push_wake_result(Err(err("A")));
        b.push_wake_result(Err(err("B")));

        exec.wake().await.unwrap();

        assert_eq!(a.count_op("wake"), 2, "A tried in main round and reprobe");
        assert_eq!(
            b.count_op("wake"),
            2,
            "B failed the main round, succeeded in the reprobe loop"
        );
        assert_eq!(
            exec.blank_owner_for_test(),
            Some(0),
            "non-owner success in the reprobe-heal loop must NOT clear ownership"
        );
    }

    #[tokio::test]
    async fn wake_once_reprobe_heal_keeps_owner_when_non_owner_succeeds() {
        // Same reprobe-path negative scenario through wake_once(): single
        // main pass fails for both controllers, reprobe loop runs, A fails
        // again, B succeeds there. Owner must stay A.
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let b = FakeController::new("B", vec![BlankMode::PowerOff]);
        let (exec, _) = executor_with(vec![a.clone(), b.clone()], default_retry());

        exec.blank(BlankMode::PowerOff).await.unwrap();
        assert_eq!(exec.blank_owner_for_test(), Some(0));

        a.push_wake_result(Err(err("A")));
        a.push_wake_result(Err(err("A")));
        b.push_wake_result(Err(err("B")));

        exec.wake_once().await.unwrap();

        assert_eq!(a.count_op("wake"), 2, "A tried in single pass and reprobe");
        assert_eq!(
            b.count_op("wake"),
            2,
            "B failed the single pass, succeeded in the reprobe loop"
        );
        assert_eq!(
            exec.blank_owner_for_test(),
            Some(0),
            "non-owner success in the reprobe-heal loop must NOT clear ownership"
        );
    }

    #[tokio::test]
    async fn rebuild_with_unchanged_chain_wakes_the_recorded_owner_first() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let b = FakeController::new("B", vec![BlankMode::PowerOff]);
        let owners = Arc::new(BlankOwnerRegistry::new());
        a.set_available(false);
        let original = executor_with_shared_owners(
            vec![a.clone(), b.clone()],
            Arc::clone(&owners),
            "chain-a-b",
        );
        original.blank(BlankMode::PowerOff).await.unwrap();
        assert_eq!(original.blank_owner_for_test(), Some(1));

        a.set_available(true);
        let rebuilt = executor_with_shared_owners(vec![a.clone(), b.clone()], owners, "chain-a-b");
        rebuilt.wake().await.unwrap();

        assert_eq!(b.count_op("wake"), 1);
        assert_eq!(a.count_op("wake"), 0);
    }

    #[tokio::test]
    async fn rebuild_with_changed_chain_drops_the_recorded_owner() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let b = FakeController::new("B", vec![BlankMode::PowerOff]);
        let owners = Arc::new(BlankOwnerRegistry::new());
        a.set_available(false);
        let original = executor_with_shared_owners(
            vec![a.clone(), b.clone()],
            Arc::clone(&owners),
            "chain-a-b",
        );
        original.blank(BlankMode::PowerOff).await.unwrap();

        a.set_available(true);
        let rebuilt =
            executor_with_shared_owners(vec![a.clone(), b.clone()], owners, "changed-chain");
        rebuilt.wake().await.unwrap();

        assert_eq!(a.count_op("wake"), 1);
        assert_eq!(b.count_op("wake"), 0);
    }

    #[tokio::test]
    async fn rebuild_with_cosmetic_edit_wakes_the_recorded_owner_first() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let b = FakeController::new("B", vec![BlankMode::PowerOff]);
        let owners = Arc::new(BlankOwnerRegistry::new());
        let original_config = chain_config();
        a.set_available(false);
        let original = executor_with_shared_owners(
            vec![a.clone(), b.clone()],
            Arc::clone(&owners),
            &crate::registry::controller_chain_fingerprint(&original_config),
        );
        original.blank(BlankMode::PowerOff).await.unwrap();

        let mut cosmetic_edit = original_config;
        cosmetic_edit.panel_type = PanelType::QdOled;
        a.set_available(true);
        let rebuilt = executor_with_shared_owners(
            vec![a.clone(), b.clone()],
            owners,
            &crate::registry::controller_chain_fingerprint(&cosmetic_edit),
        );
        rebuilt.wake().await.unwrap();

        assert_eq!(b.count_op("wake"), 1);
        assert_eq!(a.count_op("wake"), 0);
    }

    #[tokio::test]
    async fn rebuild_with_changed_ddc_target_drops_the_recorded_owner() {
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let b = FakeController::new("B", vec![BlankMode::PowerOff]);
        let owners = Arc::new(BlankOwnerRegistry::new());
        let original_config = chain_config();
        a.set_available(false);
        let original = executor_with_shared_owners(
            vec![a.clone(), b.clone()],
            Arc::clone(&owners),
            &crate::registry::controller_chain_fingerprint(&original_config),
        );
        original.blank(BlankMode::PowerOff).await.unwrap();

        let mut dispatch_edit = original_config;
        dispatch_edit.ddc_display = Some("2-1".into());
        a.set_available(true);
        let rebuilt = executor_with_shared_owners(
            vec![a.clone(), b.clone()],
            owners,
            &crate::registry::controller_chain_fingerprint(&dispatch_edit),
        );
        rebuilt.wake().await.unwrap();

        assert_eq!(a.count_op("wake"), 1);
        assert_eq!(b.count_op("wake"), 0);
    }

    // ── Task 3 fix-round Must 2: non-owner fallback success retains owner ───

    #[tokio::test]
    async fn wake_retains_owner_when_owner_wake_fails_and_fallback_succeeds() {
        // A is the owner (sole controller when it blanks). A's wake fails;
        // B (non-owner fallback) succeeds. Per invariant, only the owner's
        // *own* successful wake clears ownership — a non-owner fallback
        // success must retain it.
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let b = FakeController::new("B", vec![BlankMode::PowerOff]);
        let (exec, _) = executor_with(vec![a.clone(), b.clone()], default_retry());

        exec.blank(BlankMode::PowerOff).await.unwrap();
        assert_eq!(
            exec.blank_owner_for_test(),
            Some(0),
            "A (chain index 0) becomes owner after the successful blank"
        );

        // default_retry has wake_retries: 0, so wake() runs exactly one
        // round — a single scripted owner-wake Err is enough.
        a.push_wake_result(Err(err("A")));

        exec.wake().await.unwrap();

        assert_eq!(a.count_op("wake"), 1, "owner A tried first and failed");
        assert_eq!(b.count_op("wake"), 1, "fallback B tried and succeeded");
        assert_eq!(
            exec.blank_owner_for_test(),
            Some(0),
            "non-owner fallback success must NOT clear ownership"
        );
    }

    #[tokio::test]
    async fn wake_once_retains_owner_when_owner_wake_fails_and_fallback_succeeds() {
        // Same scenario as
        // `wake_retains_owner_when_owner_wake_fails_and_fallback_succeeds`
        // but through the single-attempt `wake_once()` path.
        let a = FakeController::new("A", vec![BlankMode::PowerOff]);
        let b = FakeController::new("B", vec![BlankMode::PowerOff]);
        let (exec, _) = executor_with(vec![a.clone(), b.clone()], default_retry());

        exec.blank(BlankMode::PowerOff).await.unwrap();
        assert_eq!(
            exec.blank_owner_for_test(),
            Some(0),
            "A (chain index 0) becomes owner after the successful blank"
        );

        a.push_wake_result(Err(err("A")));

        exec.wake_once().await.unwrap();

        assert_eq!(a.count_op("wake"), 1, "owner A tried first and failed");
        assert_eq!(b.count_op("wake"), 1, "fallback B tried and succeeded");
        assert_eq!(
            exec.blank_owner_for_test(),
            Some(0),
            "non-owner fallback success must NOT clear ownership"
        );
    }

    // ── T5 Step 7 (P1, MANDATORY): trait-boundary priority proof ────────────

    /// Proves sampler priority is honored through the `CommandSink` trait
    /// boundary — the ONE place the rules engine / wear-tracking sampler
    /// ever talks to a display — using a real `DdcciController` + `FakeVcp`
    /// + real `PanelLock`, not a hand-rolled fake that could accidentally
    /// bypass the real acquisition logic.
    ///
    /// RED-first: this test is exactly what would fail if
    /// `DisplayExecutor::read_state_sampled` were deleted and the
    /// `CommandSink` trait default (delegate to `read_state`, command
    /// priority) took over instead — the sampled call would then block
    /// and succeed just like `read_state()`, and the `assert_eq!(..,
    /// None)` below would fail. Verified by temporarily deleting the
    /// override during development (see T5.md for the pasted failure).
    #[tokio::test]
    async fn read_state_sampled_priority_observable_at_command_sink_trait_boundary() {
        use std::time::Instant;

        let ident = "i2c-dev:99 TST TEST";
        let fake = Arc::new({
            let f = crate::vcp_ops::FakeVcp::new(vec![crate::vcp_ops::VcpDisplayInfo {
                ident_string: ident.into(),
                manufacturer: None,
                model: None,
                serial: None,
            }]);
            f.expect_get(ident, 0xD6, Err("no".into())); // probe: D6 unsupported
            f
        });
        let locks = crate::ddc_lock::PanelLocks::new();
        let mut ddc = crate::ddcci::DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn crate::vcp_ops::VcpOps>,
            &locks,
        );
        ddc.probe().await.unwrap();
        let lock = ddc
            .panel_lock_for_test()
            .expect("a probed DdcciController has resolved a panel lock");

        // Wrap the real controller in the production CommandSink — the
        // executor — and erase it to `Arc<dyn CommandSink>`, exactly the
        // boundary the rules engine and the wear-tracking sampler see.
        let sink: Arc<dyn CommandSink> = Arc::new(DisplayExecutor::new(
            DisplayId("t5-panel".into()),
            vec![Box::new(ddc) as Box<dyn DisplayController>],
            BlankMode::BrightnessZero,
            default_retry(),
        ));

        // Two rounds of scripted responses. `FakeVcp::get_vcp` pops its
        // script entry before checking whether the priority gate lets the
        // transaction proceed (mirroring `RealVcp`, which can't know a
        // scripted value in advance either) — so the sampled attempt below
        // consumes one throwaway entry per code regardless of outcome; the
        // second, definitely-successful command-priority read consumes the
        // real entries.
        fake.expect_get(ident, 0x10, Ok(77)); // consumed by the sampled attempt
        fake.expect_get(ident, 0xD6, Err("no".into()));
        fake.expect_get(ident, 0x10, Ok(50)); // consumed by the command-priority read
        fake.expect_get(ident, 0xD6, Err("no".into()));

        // A "fake command" holds the panel lock on a REAL OS thread for
        // 60ms — standing in for an in-flight blank/wake elsewhere in the
        // daemon, exercising the real `PanelLock` mutex contention (not a
        // simulated announcement).
        let held_lock = Arc::clone(&lock);
        let holder = std::thread::spawn(move || {
            let _g = held_lock.command_guard();
            std::thread::sleep(Duration::from_millis(60));
        });
        // Let the holder thread actually acquire the mutex first.
        tokio::time::sleep(Duration::from_millis(15)).await;

        let sampled_start = Instant::now();
        let sampled = sink.read_state_sampled().await;
        let sampled_elapsed = sampled_start.elapsed();
        assert_eq!(
            sampled, None,
            "sampler must skip through the CommandSink trait boundary while \
             a command-path caller holds the panel lock"
        );
        assert!(
            sampled_elapsed < Duration::from_millis(30),
            "a skipped sampler read must return immediately, not block on \
             the held lock: {sampled_elapsed:?}"
        );

        // Command priority blocks until the holder releases, then
        // succeeds — the SAME scenario, proving both halves of the
        // priority contract at the same trait boundary.
        let start = Instant::now();
        let state = sink.read_state().await;
        let elapsed = start.elapsed();
        holder.join().unwrap();

        assert!(
            state.is_some(),
            "command-priority read_state must block then succeed: {state:?}"
        );
        assert!(
            elapsed >= Duration::from_millis(20),
            "read_state must have actually waited for the held lock, not \
             raced past it: {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn sampled_panel_state_reaches_a_controller_that_can_read_it() {
        let unsupported = FakeController::new("unsupported", vec![]);
        let reader = FakeController::new("reader", vec![]);
        let state = PanelState {
            power: None,
            brightness: Some(37),
        };
        reader.inner.lock().unwrap().sampled_state = Some(state.clone());
        let (exec, _) = executor_with(vec![unsupported, reader], default_retry());

        assert_eq!(
            exec.read_state_sampled().await,
            Some(state),
            "a successful fallback sample must propagate to the caller"
        );
    }

    // ── Task 6 test 6: one executor blank attempt == one DDC transaction ────

    /// Regression guard for the Task 6 post-write verification/rollback
    /// change (`DdcciController::verify_brightness_zero_write`): a single
    /// `DisplayExecutor::blank()` call against a chain of one `DdcciController`
    /// must start exactly ONE `set_vcp(0x10, 0)` transaction on the happy
    /// path (verification succeeds) — the executor's retry machinery (built
    /// for the wake burst; `blank()` has no retry loop at all) must never
    /// wrap or duplicate a blank write, and the new verification step must
    /// not either.
    ///
    /// "fork-internal write repeat is ONE transaction, not a controller
    /// retry" (Task 6 plan): the vendored `ddc-macos` fork's ARM write path
    /// performs two low-level I2C writes *inside* a single `execute_raw`
    /// call (see `vendor/ddc-macos/README.dormant.md`) — invisible above
    /// the `VcpOps::set_vcp` boundary this test observes. This test proves
    /// the layers ABOVE that boundary (executor, controller) never turn one
    /// logical write into more than one `set_vcp` call; it does not and
    /// cannot exercise the fork's internal write shape (macOS-only code,
    /// covered by the fork's own co-located tests, DEFERRED: PR CI).
    #[tokio::test]
    async fn one_executor_blank_attempt_starts_one_ddc_transaction() {
        let ident = "i2c-dev:99 TST TEST";
        let fake = Arc::new({
            let f = crate::vcp_ops::FakeVcp::new(vec![crate::vcp_ops::VcpDisplayInfo {
                ident_string: ident.into(),
                manufacturer: None,
                model: None,
                serial: None,
            }]);
            f.expect_get(ident, 0xD6, Err("no".into())); // probe: D6 unsupported
            f
        });
        let locks = crate::ddc_lock::PanelLocks::new();
        let mut ddc = crate::ddcci::DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn crate::vcp_ops::VcpOps>,
            &locks,
        );
        ddc.probe().await.unwrap();

        let sink: Arc<dyn CommandSink> = Arc::new(DisplayExecutor::new(
            DisplayId("t6-panel".into()),
            vec![Box::new(ddc) as Box<dyn DisplayController>],
            BlankMode::BrightnessZero,
            default_retry(),
        ));

        fake.expect_get(ident, 0x10, Ok(73)); // pre-write read
        fake.expect_set(ident, 0x10, 0, Ok(())); // the write
        fake.expect_get(ident, 0x10, Ok(0)); // post-write verification

        sink.blank(BlankMode::BrightnessZero).await.unwrap();

        let log = fake.take_call_log();
        let transaction_count = log
            .iter()
            .filter(|l| l.starts_with("set_vcp") && l.contains("0x10"))
            .count();
        assert_eq!(
            transaction_count, 1,
            "one executor blank attempt must start exactly one DDC \
             set_vcp(0x10, 0) transaction: {log:?}"
        );
    }
}
