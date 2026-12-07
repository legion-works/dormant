//! Per-display blank/wake state machine — the correctness-critical core of dormant.
//!
//! A [`DisplayStateMachine`] drives one display through its blank/wake lifecycle:
//! presence clears → grace countdown → blank command → presence returns → wake
//! command → active.  The machine is self-contained (no I/O) and driven by
//! [`Input`] events from the daemon event loop; it returns [`Effect`] values that
//! the caller executes.
//!
//! ## Invariants
//!
//! - Wake is never blocked by inhibitors, pauses, dwell timers, or holdoffs.
//!   A screen that won't wake is the worst failure mode.
//! - Command generations guard against stale results from timed-out or retried
//!   commands — a result with a non-matching generation is silently ignored.
//! - The status-quo interpretation always errs toward "present": an unknown zone
//!   level (never observed) is treated as present; only explicit `ZonePresent(false)`
//!   can trigger a blank.

use std::time::Duration;

use crate::types::{BlankMode, CmdFailure, DisplayId, LadderStage, StageKind, Tick};

// ── Phase ──────────────────────────────────────────────────────────────────────

/// The current state of a display in the blank/wake lifecycle.
#[derive(Debug, Clone, PartialEq)]
pub enum Phase {
    /// Display is on and the zone reports presence.
    Active,
    /// Zone has cleared; counting down before issuing a blank command.
    Grace {
        /// Monotonic instant at which the grace period expires.
        until: Tick,
    },
    /// A blank command is in flight, awaiting its result.
    Blanking,
    /// A blank is pending because no controller could attempt it.
    BlankDeferred,
    /// Display is blanked (command succeeded).
    Blanked,
    /// A wake command is in flight, awaiting its result.
    Waking,
    /// A render `ShowRender` has been emitted; awaiting the backend's
    /// `RenderResult`.
    RenderPending {
        /// Index into the display's ladder.
        idx: usize,
        /// Generation counter matching the `ShowRender` that was issued.
        r#gen: u64,
    },
    /// A render stage waits for its dwell or an external event, with or without a surface.
    Staged {
        /// Index into the display's ladder.
        idx: usize,
        /// Generation counter for the completed render attempt.
        r#gen: u64,
    },
}

// ── Overlays ───────────────────────────────────────────────────────────────────

/// Pause state for manual or scheduled display suppression.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PauseState {
    /// When `Some`, auto-resume at this monotonic instant.
    /// When `None`, the pause is indefinite (until explicit `Resume`).
    pub until: Option<Tick>,
}

/// Overlay flags that gate or suppress automatic blank transitions.
///
/// Wake transitions are never gated by overlays — presence always wakes.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Overlays {
    /// User-activity inhibitor is active (suppresses blanking while the user is
    /// at the keyboard).
    pub inhibited: bool,
    /// Manual or scheduled pause. `None` when not paused; `Some(PauseState)`
    /// when paused (indefinitely or with a deadline).
    pub paused: Option<PauseState>,
}

// ── Input ──────────────────────────────────────────────────────────────────────

/// An event fed into [`DisplayStateMachine::step`].
#[derive(Debug, Clone)]
pub enum Input {
    /// The presence sensor reports whether the zone is occupied.
    ZonePresent(bool),
    /// A monotonic tick — drives the grace countdown and wake-retry loop.
    Tick,
    /// The user-activity inhibitor state changed.
    InhibitorChanged(bool),
    /// Pause the display (blank path frozen; wake path unaffected).
    Pause {
        /// Auto-resume deadline, or `None` for indefinite.
        until: Option<Tick>,
    },
    /// Resume a previously paused display.
    Resume,
    /// Result of a previously issued blank command.
    BlankResult {
        /// Generation counter matching the `IssueBlank` that was sent.
        ///
        /// `r#gen` because `gen` is a reserved keyword in Rust 2024.
        r#gen: u64,
        /// `Ok(())` if the blank succeeded; `Err(CmdFailure)` on failure.
        result: Result<(), crate::types::CmdFailure>,
    },
    /// Result of a previously issued wake command.
    WakeResult {
        /// Generation counter matching the `IssueWake` that was sent.
        r#gen: u64,
        /// `Ok(())` if the wake succeeded; `Err(CmdFailure)` on failure.
        result: Result<(), crate::types::CmdFailure>,
    },
    /// Force-immediate blank (operator override — bypasses grace, inhibitors,
    /// pauses, holdoffs, and dwell timers).
    ForceBlank,
    /// Force-immediate wake (operator override).
    ForceWake,
    /// Walk the configured render/stage/controller ladder from its first
    /// stage.  The safe alternative to [`Input::ForceBlank`] (issue #124) —
    /// enters the same ladder path that a vacant rule would initiate, so a
    /// render overlay gets shown before any hardware blank fires.  In the
    /// `Active` and `Grace` phases this skips grace and enters the ladder
    /// directly (operator-initiated, not a sensor edge).
    SoftBlank,
    /// Accept physical ownership without wake, and enter one soft stage.
    InputLockRefuseArrival,
    /// A stage-dwell timer has fired — advance to the next ladder rung.
    ///
    /// Distinct from [`Input::Tick`] so stale ticks from a prior stage
    /// generation are naturally dropped by the gen-matching logic.
    StageTick {
        /// Generation counter matching the current stage.
        r#gen: u64,
    },
    /// Result of a previously issued render command (from
    /// [`Effect::ShowRender`]).
    RenderResult {
        /// Generation counter matching the `ShowRender` that was issued.
        r#gen: u64,
        /// `Ok(())` if the render succeeded; `Err(CmdFailure)` on failure.
        result: Result<(), crate::types::CmdFailure>,
    },
    /// Input wake event from the render surface (keyboard / mouse / touch
    /// grabbed by the layer-shell overlay).  Treated the same as zone-presence
    /// for waking.
    InputWake,
    /// The external ownership gate changed state.
    ///
    /// `true` → this daemon instance owns the display and may drive it.
    /// `false` → another instance owns it; yield any active stage and
    /// do not enter new ones.
    OwnershipChanged(bool),
}

// ── Effect ─────────────────────────────────────────────────────────────────────

/// An effect emitted by [`DisplayStateMachine::step`] for the caller to execute.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// Issue a blank command to the display controller.
    IssueBlank {
        /// Monotonically increasing generation counter for stale-detection.
        r#gen: u64,
        /// The blank mode to use.
        mode: BlankMode,
    },
    /// Issue a wake command to the display controller.
    IssueWake {
        /// Monotonically increasing generation counter for stale-detection.
        r#gen: u64,
    },
    /// Schedule a [`Input::Tick`] at the given monotonic instant.
    ScheduleTickAt(Tick),
    /// Log the first deferral in a pending blank episode.
    WarnBlankDeferred(String),
    /// Record a state transition for logging/metrics.
    LogTransition {
        /// Literal name of the source phase.
        from: &'static str,
        /// Literal name of the destination phase.
        to: &'static str,
        /// Literal cause string (grep-stable for alerting).
        cause: &'static str,
    },
    /// Show a render surface for a ladder stage (layer-shell overlay).
    ShowRender {
        /// Monotonically increasing stage generation counter.
        r#gen: u64,
        /// Index into the display's ladder.
        idx: usize,
        /// The stage kind — tells the render backend which surface to build.
        kind: StageKind,
    },
    /// Tear down any active render surface on this display.
    TeardownRender {
        /// Stage generation counter — the engine matches this to the owning
        /// stage so that stale teardowns are harmless.
        r#gen: u64,
    },
    /// Schedule a [`Input::StageTick`] at the given monotonic instant.
    ScheduleStageTickAt {
        /// Stage generation counter — allows the engine to drop a tick that
        /// fires for an already-advanced stage.
        r#gen: u64,
        /// Monotonic instant at which to deliver the `StageTick`.
        at: Tick,
    },
}

// ── SmTimings ──────────────────────────────────────────────────────────────────

/// Timing parameters for a [`DisplayStateMachine`], built from rule + daemon
/// config by the caller.
///
/// `min_blank_time` is **reserved**: no M1 transition consumes it.
/// Wake-on-presence always wins; the field exists for M2 auto-cycling features.
#[derive(Debug, Clone)]
pub struct SmTimings {
    /// Debounce period before a blank is issued after the zone clears.
    pub grace_period: Duration,
    /// Reserved for M2 auto-cycling; not consumed by any M1 transition.
    pub min_blank_time: Duration,
    /// Minimum time a display must stay awake before it can be blanked again
    /// (anti-flap dwell on the blank path).
    pub min_wake_time: Duration,
    /// How long after daemon startup before the first blank is permitted
    /// (allows sensors to stabilise).
    pub startup_holdoff: Duration,
    /// Interval between wake retries when a wake command fails.
    pub wake_retry_interval: Duration,
}

// ── DisplayStateMachine ────────────────────────────────────────────────────────

/// Per-display state machine that drives blank/wake commands.
///
/// All fields are private — the public API is [`DisplayStateMachine::step`],
/// [`DisplayStateMachine::phase`], [`DisplayStateMachine::phase_name`],
/// [`DisplayStateMachine::overlays`], [`DisplayStateMachine::cmd_gen`],
/// [`DisplayStateMachine::restore`], and
/// [`DisplayStateMachine::set_input_wake_hold_active`].
#[allow(clippy::struct_excessive_bools)]
pub struct DisplayStateMachine {
    phase: Phase,
    overlays: Overlays,
    /// Monotonically increasing command generation counter.
    cmd_gen: u64,
    /// Generation of the last issued blank command, for stale-detection.
    last_blank_gen: Option<u64>,
    blank_attempt_mode: BlankMode,
    blank_attempt_at: Tick,
    blank_retry_at: Option<Tick>,
    /// Generation of the last issued wake command, for stale-detection.
    last_wake_gen: Option<u64>,
    /// When the last successful wake completed.
    last_wake: Option<Tick>,
    /// When the last successful blank completed.
    last_blank: Option<Tick>,
    /// Monotonic instant when this machine was created (for startup holdoff).
    started_at: Tick,
    /// The primary blank mode — derived from the first [`StageKind::Controller`]
    /// in the ladder, or `PowerOff` if the ladder is render-only.
    blank_mode: BlankMode,
    /// The display's escalation ladder.
    ladder: Vec<LadderStage>,
    /// Monotonically increasing stage generation counter — bumped on every
    /// stage entry so that stale ticks and results from a prior stage are
    /// silently dropped.
    stage_gen: u64,
    /// The current ladder index, or `None` when not in a ladder stage
    /// (Active, Grace, Waking).
    current_stage: Option<usize>,
    /// When `Some`, the stage-dwell countdown is frozen with this much time
    /// remaining.  Set when inhibitor or pause activates during a staged
    /// dwell; cleared when both are removed.  Mirrors `grace_frozen_remaining`.
    stage_dwell_frozen_remaining: Option<Duration>,
    /// The absolute monotonic deadline of the currently scheduled stage tick.
    /// Used to compute the remaining dwell at freeze time so the countdown is
    /// preserved correctly across freeze/unfreeze cycles.
    scheduled_stage_deadline: Option<Tick>,
    /// Whether the external ownership gate denies ownership.
    ///
    /// When `true`, the machine will not enter blank stages and will yield
    /// any active render/controller stage back to `Active`.
    owned: bool,
    /// Timing parameters.
    timings: SmTimings,
    /// Set when presence arrives during a blank command — the machine will
    /// transition to waking as soon as the blank result confirms.
    pending_wake: bool,
    /// When `true`, [`enter_active`] skips the deferred Grace chain that
    /// normally follows a wake while the zone is known absent.  Set by the
    /// rules engine when an `InputWake` arrives from an operator at a blanked
    /// display in a vacant room; cleared by the engine when the hold expires
    /// or presence returns.  See issue #125.
    input_wake_hold_active: bool,
    input_lock_single_stage: bool,
    /// Reserved for M2 auto-cycling; not consumed by any M1 transition.
    #[allow(dead_code)]
    pending_reblank: bool,
    /// Last observed zone level from `Input::ZonePresent`. `None` until the
    /// first `ZonePresent` input arrives.
    zone_present: Option<bool>,
    user_idle: bool,
    /// When `Some`, the grace countdown is frozen with this much time
    /// remaining.  Set when inhibitor or pause activates during Grace; cleared
    /// when both inhibitor and pause are removed.
    grace_frozen_remaining: Option<Duration>,
}

/// Derive the primary blank mode from a ladder — the first controller stage's
/// mode, or `PowerOff` if the ladder is render-only.
#[must_use]
pub fn primary_blank_mode(ladder: &[LadderStage]) -> BlankMode {
    for stage in ladder {
        if let StageKind::Controller(m) = stage.kind {
            return m;
        }
    }
    BlankMode::PowerOff
}

impl DisplayStateMachine {
    /// Create a new state machine starting in [`Phase::Active`].
    #[must_use]
    pub fn new(timings: SmTimings, ladder: Vec<LadderStage>, now: Tick) -> Self {
        let blank_mode = primary_blank_mode(&ladder);
        Self {
            phase: Phase::Active,
            overlays: Overlays::default(),
            cmd_gen: 0,
            last_blank_gen: None,
            blank_attempt_mode: blank_mode,
            blank_attempt_at: now,
            blank_retry_at: None,
            last_wake_gen: None,
            last_wake: None,
            last_blank: None,
            started_at: now,
            blank_mode,
            ladder,
            stage_gen: 0,
            current_stage: None,
            stage_dwell_frozen_remaining: None,
            owned: true,
            timings,
            pending_wake: false,
            pending_reblank: false,
            zone_present: None,
            user_idle: false,
            grace_frozen_remaining: None,
            input_wake_hold_active: false,
            input_lock_single_stage: false,
            scheduled_stage_deadline: None,
        }
    }

    /// Restore a state machine from a snapshot (e.g. after a daemon reload).
    ///
    /// `cmd_gen` carries over to avoid generation reuse.  Runtime-only state
    /// (overlays, pending flags, zone level, frozen grace) is reset.
    ///
    /// Returns `(Self, Vec<Effect>)` with any initial scheduling effects the
    /// restored phase requires: a `ScheduleTickAt` for Waking or Grace, so
    /// the machine owns its own exit driver from the moment it is restored.
    #[must_use]
    pub fn restore(
        timings: SmTimings,
        ladder: Vec<LadderStage>,
        phase: Phase,
        cmd_gen: u64,
        now: Tick,
    ) -> (Self, Vec<Effect>) {
        let blank_mode = primary_blank_mode(&ladder);
        let mut sm = Self {
            phase: Phase::Active, // placeholder, overwritten below
            overlays: Overlays::default(),
            cmd_gen,
            last_blank_gen: None,
            blank_attempt_mode: blank_mode,
            blank_attempt_at: now,
            blank_retry_at: None,
            last_wake_gen: None,
            last_wake: None,
            last_blank: None,
            started_at: now,
            blank_mode,
            ladder,
            stage_gen: 0,
            current_stage: None,
            stage_dwell_frozen_remaining: None,
            owned: true,
            timings,
            pending_wake: false,
            pending_reblank: false,
            zone_present: None,
            user_idle: false,
            grace_frozen_remaining: None,
            input_wake_hold_active: false,
            input_lock_single_stage: false,
            scheduled_stage_deadline: None,
        };

        let effects = match phase {
            Phase::Waking => {
                sm.phase = Phase::Waking;
                vec![Effect::ScheduleTickAt(Tick(
                    now.0 + sm.timings.wake_retry_interval,
                ))]
            }
            Phase::Grace { until } => {
                sm.phase = Phase::Grace { until };
                // Overlays are reset — not frozen — so schedule the tick.
                vec![Effect::ScheduleTickAt(until)]
            }
            Phase::BlankDeferred => vec![],
            Phase::Blanked => {
                sm.phase = Phase::Blanked;
                sm.last_blank = Some(now);
                vec![]
            }
            other => {
                sm.phase = other;
                vec![]
            }
        };

        (sm, effects)
    }

    /// Feed an input event and return zero or more effects to execute.
    ///
    /// The match is exhaustive over all (phase, input) pairs — no catch-all arm
    /// so that every combination is explicitly reasoned about.
    #[must_use]
    #[allow(clippy::too_many_lines, clippy::match_same_arms)]
    pub fn step(&mut self, input: Input, now: Tick) -> Vec<Effect> {
        let result = match (&self.phase, input) {
            (_, Input::InputLockRefuseArrival) => self.refuse_input_arrival(now),
            // ── Active ──────────────────────────────────────────────────────
            // Zone becomes absent → start grace countdown (pre-frozen if
            // inhibitor or pause is already active).
            (Phase::Active, Input::ZonePresent(present)) => {
                self.zone_present = Some(present);
                if present {
                    vec![]
                } else {
                    self.enter_grace(
                        now,
                        if self.user_idle {
                            "user_idle"
                        } else {
                            "zone_clear"
                        },
                    )
                }
            }
            // Tick in Active: only serves pause auto-resume.
            (Phase::Active, Input::Tick) => self.maybe_auto_resume(now),
            // Inhibitor changes are recorded; they gate blank at Grace expiry.
            (Phase::Active, Input::InhibitorChanged(inhibited)) => {
                self.overlays.inhibited = inhibited;
                vec![]
            }
            // Pause records the overlay and optionally schedules auto-resume.
            (Phase::Active, Input::Pause { until }) => {
                self.overlays.paused = Some(PauseState { until });
                if let Some(deadline) = until {
                    vec![Effect::ScheduleTickAt(deadline)]
                } else {
                    vec![]
                }
            }
            // Resume clears the pause overlay.
            (Phase::Active, Input::Resume) => {
                self.overlays.paused = None;
                vec![]
            }
            // Stale blank result — no blank was issued from Active.
            (Phase::Active, Input::BlankResult { .. }) => {
                vec![]
            }
            // Stale wake result — no wake was issued from Active.
            (Phase::Active, Input::WakeResult { .. }) => {
                vec![]
            }
            // ForceBlank bypasses grace, inhibitors, and dwell.
            (Phase::Active, Input::ForceBlank) => self.issue_blank(vec![Effect::LogTransition {
                from: "active",
                to: "blanking",
                cause: "force_blank",
            }]),
            // SoftBlank enters the configured ladder from stage 0 (issue #124).
            (Phase::Active, Input::SoftBlank) => self.enter_ladder_stage(0, now, "soft_blank"),
            // ForceWake in Active is a no-op — already awake.
            (Phase::Active, Input::ForceWake) => {
                vec![]
            }
            // InputWake in Active is a no-op — already awake.
            (Phase::Active, Input::InputWake) => {
                vec![]
            }
            // Ownership gain re-drives the physical panel when it is needed.
            (Phase::Active, Input::OwnershipChanged(owns)) => {
                if owns {
                    self.reconcile_ownership_gain(now, "active")
                } else {
                    self.owned = false;
                    vec![]
                }
            }
            // Stale stage-tick / render-result — ignored.
            (Phase::Active, Input::StageTick { .. } | Input::RenderResult { .. }) => {
                vec![]
            }

            // ── Grace ───────────────────────────────────────────────────────
            // Presence returns during grace → cancel blank, go active.
            (Phase::Grace { .. }, Input::ZonePresent(present)) => {
                self.zone_present = Some(present);
                if present {
                    self.enter_active(now, "presence_during_grace")
                } else {
                    // Re-assertion of absence; no change.
                    vec![]
                }
            }
            // Grace tick — check expiry and blanket gates.
            (Phase::Grace { until }, Input::Tick) => {
                let until = *until;

                // Pause auto-resume fires first.  If it unfreezes the
                // countdown, the recomputed until + schedule is
                // authoritative — return immediately so expiry-eval runs
                // on its own tick, never against the stale `until`.
                let was_frozen = self.grace_frozen_remaining.is_some();
                let mut effects = self.maybe_auto_resume(now);
                if was_frozen && self.grace_frozen_remaining.is_none() {
                    // Auto-resume just unfroze the grace — new until has
                    // been computed and scheduled.  Return; the
                    // rescheduled tick will evaluate expiry correctly.
                    return effects;
                }

                // If the countdown is frozen, the tick is ignored.
                if self.grace_frozen_remaining.is_some() {
                    return effects;
                }

                // Belt-and-braces: if an overlay arrived after Grace entry
                // (e.g. restore path), freeze the countdown now.
                if self.overlays.inhibited || self.overlays.paused.is_some() {
                    self.freeze_grace(until.0, now.0);
                    return effects;
                }

                // Not yet expired.
                if now < until {
                    return effects;
                }

                // Check blank gates: startup holdoff, min-wake dwell.
                // (inhibitor/pause already handled above — they trigger
                // freeze, not a simple gate check.)

                let mut blocked = false;
                let mut reschedule_at = now.0;

                // Startup holdoff: gate the first blank only.
                let elapsed = now.0.duration_since(self.started_at.0);
                if elapsed < self.timings.startup_holdoff {
                    blocked = true;
                    let candidate = self.started_at.0 + self.timings.startup_holdoff;
                    if candidate > reschedule_at {
                        reschedule_at = candidate;
                    }
                }

                // Min-wake dwell: prevent rapid blank→wake→blank cycling.
                if let Some(lw) = self.last_wake {
                    let since_wake = now.0.duration_since(lw.0);
                    if since_wake < self.timings.min_wake_time {
                        blocked = true;
                        let candidate = lw.0 + self.timings.min_wake_time;
                        if candidate > reschedule_at {
                            reschedule_at = candidate;
                        }
                    }
                }

                if blocked {
                    effects.push(Effect::ScheduleTickAt(Tick(reschedule_at)));
                    return effects;
                }

                // Ownership gate: deny entry if we don't own the display.
                if !self.owned {
                    return effects;
                }

                // All gates passed — enter the first ladder stage.
                effects.append(&mut self.enter_ladder_stage(0, now, "grace_expired"));
                effects
            }
            // Inhibitor activation during Grace: freeze the countdown.
            (Phase::Grace { until }, Input::InhibitorChanged(inhibited)) => {
                self.overlays.inhibited = inhibited;
                if inhibited {
                    self.freeze_grace(until.0, now.0);
                    vec![]
                } else {
                    self.unfreeze_grace(now)
                }
            }
            // Pause during Grace: freeze the countdown like inhibitor.
            (Phase::Grace { until }, Input::Pause { until: pause_until }) => {
                let was_paused = self.overlays.paused.is_some();
                self.overlays.paused = Some(PauseState { until: pause_until });
                let mut effects = Vec::new();
                if !was_paused {
                    self.freeze_grace(until.0, now.0);
                }
                if let Some(deadline) = pause_until {
                    effects.push(Effect::ScheduleTickAt(deadline));
                }
                effects
            }
            // Resume during Grace: unfreeze if all freeze sources are gone.
            (Phase::Grace { .. }, Input::Resume) => {
                self.overlays.paused = None;
                self.unfreeze_grace(now)
            }
            // Stale blank result — ignored.
            (Phase::Grace { .. }, Input::BlankResult { .. }) => {
                vec![]
            }
            // Stale wake result — ignored.
            (Phase::Grace { .. }, Input::WakeResult { .. }) => {
                vec![]
            }
            // ForceBlank bypasses grace, inhibitors, and dwell.
            (Phase::Grace { .. }, Input::ForceBlank) => {
                self.grace_frozen_remaining = None;
                self.issue_blank(vec![Effect::LogTransition {
                    from: "grace",
                    to: "blanking",
                    cause: "force_blank",
                }])
            }
            // SoftBlank clears the frozen countdown and enters the ladder (issue #124).
            (Phase::Grace { .. }, Input::SoftBlank) => {
                self.grace_frozen_remaining = None;
                self.enter_ladder_stage(0, now, "soft_blank")
            }
            // ForceWake during Grace: abort countdown, go active.
            // Routes through enter_active so an absent zone immediately
            // re-enters Grace (display gets grace_period of screen time,
            // then normal rules resume).
            (Phase::Grace { .. }, Input::ForceWake) => {
                self.grace_frozen_remaining = None;
                self.enter_active(now, "force_wake")
            }
            // InputWake during Grace: treat like ForceWake — wake immediately.
            (Phase::Grace { .. }, Input::InputWake) => {
                self.grace_frozen_remaining = None;
                self.enter_active(now, "input_wake")
            }
            // Ownership gain during Grace never interrupts the blank countdown.
            (Phase::Grace { .. }, Input::OwnershipChanged(owns)) => {
                if owns {
                    self.reconcile_ownership_gain(now, "grace")
                } else {
                    self.owned = false;
                    vec![]
                }
            }
            // Stale stage-tick / render-result during Grace — ignored.
            (Phase::Grace { .. }, Input::StageTick { .. } | Input::RenderResult { .. }) => {
                vec![]
            }

            // ── Blanking ────────────────────────────────────────────────────
            // Presence during blanking: defer wake until blank result arrives.
            (Phase::Blanking, Input::ZonePresent(present)) => {
                self.zone_present = Some(present);
                if present {
                    self.pending_wake = true;
                }
                vec![]
            }
            // Tick in Blanking: waiting for BlankResult; no action.
            (Phase::Blanking, Input::Tick) => self.maybe_auto_resume(now),
            // Inhibitor in Blanking: record; does not affect in-flight command.
            (Phase::Blanking, Input::InhibitorChanged(inhibited)) => {
                self.overlays.inhibited = inhibited;
                vec![]
            }
            // Pause in Blanking: record; does not affect in-flight command.
            (Phase::Blanking, Input::Pause { until }) => {
                self.overlays.paused = Some(PauseState { until });
                if let Some(deadline) = until {
                    vec![Effect::ScheduleTickAt(deadline)]
                } else {
                    vec![]
                }
            }
            // Resume in Blanking.
            (Phase::Blanking, Input::Resume) => {
                self.overlays.paused = None;
                vec![]
            }
            // BlankResult with matching generation: process.
            (Phase::Blanking, Input::BlankResult { r#gen, result }) => {
                self.complete_blank(r#gen, result, now)
            }
            // Stale wake result — ignored.
            (Phase::Blanking, Input::WakeResult { .. }) => {
                vec![]
            }
            // ForceBlank in Blanking: already blanking; no-op.
            (Phase::Blanking, Input::ForceBlank) => {
                vec![]
            }
            // SoftBlank in Blanking: already blanking through the ladder; no-op.
            (Phase::Blanking, Input::SoftBlank) => {
                vec![]
            }
            // ForceWake in Blanking: defer to after blank result.
            (Phase::Blanking, Input::ForceWake) => {
                self.pending_wake = true;
                vec![]
            }
            // InputWake in Blanking: same as ForceWake via pending_wake.
            (Phase::Blanking, Input::InputWake) => {
                self.pending_wake = true;
                vec![]
            }
            // Ownership gain during blanking defers reconciliation to the result.
            (Phase::Blanking, Input::OwnershipChanged(owns)) => {
                if owns {
                    self.reconcile_ownership_gain(now, "blanking")
                } else {
                    self.owned = false;
                    vec![]
                }
            }
            // Stale stage-tick / render-result during Blanking — ignored.
            (Phase::Blanking, Input::StageTick { .. } | Input::RenderResult { .. }) => {
                vec![]
            }
            (Phase::BlankDeferred, input) => self.step_blank_deferred(input, now),

            // ── Blanked ─────────────────────────────────────────────────────
            // Presence returns → wake immediately.
            (Phase::Blanked, Input::ZonePresent(present)) => {
                self.zone_present = Some(present);
                if present {
                    self.issue_wake(
                        vec![Effect::LogTransition {
                            from: "blanked",
                            to: "waking",
                            cause: "presence_detected",
                        }],
                        now,
                    )
                } else {
                    vec![]
                }
            }
            // Tick in Blanked: no action.
            (Phase::Blanked, Input::Tick) => self.maybe_auto_resume(now),
            // Inhibitor in Blanked: record; wake path is unaffected.
            (Phase::Blanked, Input::InhibitorChanged(inhibited)) => {
                self.overlays.inhibited = inhibited;
                vec![]
            }
            // Pause in Blanked: record; wake path is unaffected.
            (Phase::Blanked, Input::Pause { until }) => {
                self.overlays.paused = Some(PauseState { until });
                if let Some(deadline) = until {
                    vec![Effect::ScheduleTickAt(deadline)]
                } else {
                    vec![]
                }
            }
            // Resume in Blanked.
            (Phase::Blanked, Input::Resume) => {
                self.overlays.paused = None;
                vec![]
            }
            // Stale blank result — ignored.
            (Phase::Blanked, Input::BlankResult { .. }) => {
                vec![]
            }
            // Stale wake result — ignored.
            (Phase::Blanked, Input::WakeResult { .. }) => {
                vec![]
            }
            // Stale render result — ignored.
            (Phase::Blanked, Input::RenderResult { .. }) => {
                vec![]
            }
            // ForceBlank in Blanked: already blanked; no-op.
            (Phase::Blanked, Input::ForceBlank) => {
                vec![]
            }
            // SoftBlank in Blanked: already at rest; no-op.
            (Phase::Blanked, Input::SoftBlank) => {
                vec![]
            }
            // ForceWake in Blanked: wake immediately.
            (Phase::Blanked, Input::ForceWake) => self.issue_wake(
                vec![Effect::LogTransition {
                    from: "blanked",
                    to: "waking",
                    cause: "force_wake",
                }],
                now,
            ),
            // InputWake in Blanked: same as presence — wake.
            (Phase::Blanked, Input::InputWake) => self.issue_wake(
                vec![Effect::LogTransition {
                    from: "blanked",
                    to: "waking",
                    cause: "input_wake",
                }],
                now,
            ),
            // StageTick with matching generation: advance to next rung.
            (Phase::Blanked, Input::StageTick { r#gen }) => {
                if r#gen != self.stage_gen {
                    // Stale — tick belongs to a prior stage generation.
                    vec![]
                } else if self.stage_advance_frozen() || self.overlays.inhibited || !self.owned {
                    vec![]
                } else {
                    self.advance_stage(now, "stage_tick")
                }
            }
            // OwnershipChanged: if we lose ownership while blanked, yield.
            (Phase::Blanked, Input::OwnershipChanged(owns)) => {
                if owns {
                    self.reconcile_ownership_gain(now, "blanked")
                } else {
                    self.owned = false;
                    self.enter_active(now, "ownership_yielded")
                }
            }

            // ── Waking ──────────────────────────────────────────────────────
            // Zone level is recorded but wake completes first.
            (Phase::Waking, Input::ZonePresent(present)) => {
                self.zone_present = Some(present);
                vec![]
            }
            // Tick in Waking: re-issue wake (liveness — never gated).
            (Phase::Waking, Input::Tick) => {
                let mut effects = self.maybe_auto_resume(now);
                effects.push(Effect::LogTransition {
                    from: "waking",
                    to: "waking",
                    cause: "wake_retry_scheduled",
                });
                effects.append(&mut self.issue_wake(vec![], now));
                // issue_wake already schedules the next retry tick — no
                // extra ScheduleTickAt needed here.
                effects
            }
            // Inhibitor in Waking: recorded but does not gate wake.
            (Phase::Waking, Input::InhibitorChanged(inhibited)) => {
                self.overlays.inhibited = inhibited;
                vec![]
            }
            // Pause in Waking: recorded but does not gate wake.
            (Phase::Waking, Input::Pause { until }) => {
                self.overlays.paused = Some(PauseState { until });
                if let Some(deadline) = until {
                    vec![Effect::ScheduleTickAt(deadline)]
                } else {
                    vec![]
                }
            }
            // Resume in Waking.
            (Phase::Waking, Input::Resume) => {
                self.overlays.paused = None;
                vec![]
            }
            // Stale blank result — ignored.
            (Phase::Waking, Input::BlankResult { .. }) => {
                vec![]
            }
            // WakeResult with matching generation: process.
            (Phase::Waking, Input::WakeResult { r#gen, result }) => {
                if Some(r#gen) != self.last_wake_gen {
                    // Stale generation — ignore, but still fall through to
                    // the end-of-step invariant check below.
                    vec![]
                } else if result.is_ok() {
                    self.last_wake = Some(now);
                    self.last_blank = None;
                    self.enter_active(now, "wake_completed")
                } else {
                    // Wake failed: immediately re-issue with fresh gen (the
                    // executor's own burst already backed off) and schedule
                    // the next retry tick.
                    let mut effects = vec![Effect::LogTransition {
                        from: "waking",
                        to: "waking",
                        cause: "wake_retry",
                    }];
                    effects.append(&mut self.issue_wake(vec![], now));
                    effects
                }
            }
            // ForceBlank in Waking: cancel the wake loop, blank immediately.
            (Phase::Waking, Input::ForceBlank) => self.issue_blank(vec![Effect::LogTransition {
                from: "waking",
                to: "blanking",
                cause: "force_blank",
            }]),
            // SoftBlank while Waking is intentionally ignored: the in-flight
            // wake retry remains the sole exit driver until the panel is awake.
            (Phase::Waking, Input::SoftBlank) => vec![],
            // ForceWake in Waking: restart the wake attempt with a fresh
            // generation.
            (Phase::Waking, Input::ForceWake) => self.issue_wake(vec![], now),
            // InputWake in Waking: same as ForceWake.
            (Phase::Waking, Input::InputWake) => self.issue_wake(vec![], now),
            // Ownership gain leaves an in-flight wake on its retry path.
            (Phase::Waking, Input::OwnershipChanged(owns)) => {
                if owns {
                    self.reconcile_ownership_gain(now, "waking")
                } else {
                    self.owned = false;
                    vec![]
                }
            }
            // Stale stage-tick / render-result during Waking — ignored.
            (Phase::Waking, Input::StageTick { .. } | Input::RenderResult { .. }) => {
                vec![]
            }

            // ── RenderPending ────────────────────────────────────────────────
            // Awaiting a render backend result.  Zone presence, input wake,
            // or force wake tears the surface down and returns to Active.
            (Phase::RenderPending { .. }, Input::ZonePresent(present)) => {
                self.zone_present = Some(present);
                if present {
                    self.teardown_render(now, "presence_detected")
                } else {
                    vec![]
                }
            }
            // Tick in RenderPending: only auto-resume applies.
            (Phase::RenderPending { .. }, Input::Tick) => self.maybe_auto_resume(now),
            // Inhibitor in RenderPending: record; wake unaffected.
            (Phase::RenderPending { .. }, Input::InhibitorChanged(inhibited)) => {
                self.overlays.inhibited = inhibited;
                vec![]
            }
            // Pause in RenderPending: record; wake unaffected.
            (Phase::RenderPending { .. }, Input::Pause { until }) => {
                self.overlays.paused = Some(PauseState { until });
                if let Some(deadline) = until {
                    vec![Effect::ScheduleTickAt(deadline)]
                } else {
                    vec![]
                }
            }
            // Resume in RenderPending.
            (Phase::RenderPending { .. }, Input::Resume) => {
                self.overlays.paused = None;
                vec![]
            }
            // RenderResult with matching generation: process.
            (
                Phase::RenderPending {
                    idx,
                    r#gen: pending_gen,
                },
                Input::RenderResult { r#gen, result },
            ) => {
                if *pending_gen != r#gen {
                    // Stale — result belongs to a prior stage.
                    vec![]
                } else if result.is_ok() {
                    let mut effects = vec![Effect::LogTransition {
                        from: "render_pending",
                        to: "staged",
                        cause: "render_succeeded",
                    }];
                    self.phase = Phase::Staged {
                        idx: *idx,
                        r#gen: *pending_gen,
                    };
                    // Schedule stage-tick if non-terminal.
                    effects.append(&mut self.schedule_stage_tick(now));
                    effects
                } else if self.ladder[*idx].dwell.is_some() {
                    // A render failure must not decrease the configured time before hardware power-off.
                    let mut effects = vec![Effect::LogTransition {
                        from: "render_pending",
                        to: "staged",
                        cause: "render_failed",
                    }];
                    self.phase = Phase::Staged {
                        idx: *idx,
                        r#gen: *pending_gen,
                    };
                    effects.append(&mut self.schedule_stage_tick(now));
                    effects
                } else {
                    self.advance_to_next_controller(now, "render_failed")
                }
            }
            // InputWake in RenderPending: tear down, go Active.
            (Phase::RenderPending { .. }, Input::InputWake) => {
                self.teardown_render(now, "input_wake")
            }
            // ForceWake in RenderPending: tear down, go Active.
            (Phase::RenderPending { .. }, Input::ForceWake) => {
                self.teardown_render(now, "force_wake")
            }
            // ForceBlank in RenderPending: tear down, blank via primary mode.
            (Phase::RenderPending { .. }, Input::ForceBlank) => {
                let r#gen = self.stage_gen;
                let mut effects = vec![Effect::TeardownRender { r#gen }];
                self.current_stage = None;
                effects.push(Effect::LogTransition {
                    from: "render_pending",
                    to: "blanking",
                    cause: "force_blank",
                });
                effects.append(&mut self.issue_blank(vec![]));
                effects
            }
            // SoftBlank in RenderPending: tear down the in-flight surface, then
            // enter the ladder from stage 0 (the configured ladder, not the
            // primary hardware mode).
            (Phase::RenderPending { .. }, Input::SoftBlank) => {
                let r#gen = self.stage_gen;
                let mut effects = vec![Effect::TeardownRender { r#gen }];
                self.current_stage = None;
                effects.push(Effect::LogTransition {
                    from: "render_pending",
                    to: "entering_ladder",
                    cause: "soft_blank",
                });
                effects.append(&mut self.enter_ladder_stage(0, now, "soft_blank"));
                effects
            }
            // OwnershipChanged in RenderPending: yield on loss.
            (Phase::RenderPending { .. }, Input::OwnershipChanged(owns)) => {
                if owns {
                    self.reconcile_ownership_gain(now, "render_pending")
                } else {
                    self.owned = false;
                    self.teardown_render(now, "ownership_yielded")
                }
            }
            // Stale blank/wake result — ignored.
            (Phase::RenderPending { .. }, Input::BlankResult { .. } | Input::WakeResult { .. }) => {
                vec![]
            }
            // StageTick in RenderPending — stale, dropped.
            (Phase::RenderPending { .. }, Input::StageTick { .. }) => {
                vec![]
            }

            // ── Staged ───────────────────────────────────────────────────────
            // Presence goes to Active with or without a render surface.
            (Phase::Staged { .. }, Input::ZonePresent(present)) => {
                self.zone_present = Some(present);
                if present {
                    self.teardown_render(now, "presence_detected")
                } else {
                    vec![]
                }
            }
            // Tick in Staged: only auto-resume applies.
            (Phase::Staged { .. }, Input::Tick) => self.maybe_auto_resume(now),
            // Inhibitor in Staged: freeze the stage advance (wake unaffected).
            (Phase::Staged { .. }, Input::InhibitorChanged(inhibited)) => {
                self.overlays.inhibited = inhibited;
                if inhibited {
                    // Freeze the dwell if there's a scheduled tick pending.
                    // Capture the remaining time so it is preserved across
                    // the freeze/unfreeze cycle.
                    let remaining = self
                        .scheduled_stage_deadline
                        .map(|d| d.0.saturating_duration_since(now.0))
                        .unwrap_or_default();
                    self.stage_dwell_frozen_remaining =
                        self.stage_dwell_frozen_remaining.or(Some(remaining));
                } else {
                    // Inhibitor cleared — re-arm the stage tick.
                    return self.rearm_stage_tick(now);
                }
                vec![]
            }
            // Pause in Staged: freeze the stage advance.
            (Phase::Staged { .. }, Input::Pause { until }) => {
                let was_paused = self.overlays.paused.is_some();
                self.overlays.paused = Some(PauseState { until });
                let mut effects = Vec::new();
                if !was_paused {
                    // Capture the remaining dwell time so the countdown is
                    // preserved correctly when the stage is re-armed.
                    let remaining = self
                        .scheduled_stage_deadline
                        .map(|d| d.0.saturating_duration_since(now.0))
                        .unwrap_or_default();
                    self.stage_dwell_frozen_remaining =
                        self.stage_dwell_frozen_remaining.or(Some(remaining));
                }
                if let Some(deadline) = until {
                    effects.push(Effect::ScheduleTickAt(deadline));
                }
                effects
            }
            // Resume in Staged: re-arm the stage tick.
            (Phase::Staged { .. }, Input::Resume) => {
                self.overlays.paused = None;
                if self.overlays.inhibited {
                    vec![]
                } else {
                    self.rearm_stage_tick(now)
                }
            }
            // StageTick with matching generation: advance to next rung.
            (Phase::Staged { .. }, Input::StageTick { r#gen }) => {
                if r#gen != self.stage_gen {
                    // Stale — tick belongs to a prior stage.
                    vec![]
                } else if self.stage_advance_frozen() || self.overlays.inhibited || !self.owned {
                    vec![]
                } else {
                    self.advance_stage(now, "stage_tick")
                }
            }
            // InputWake in Staged: tear down, go Active.
            (Phase::Staged { .. }, Input::InputWake) => self.teardown_render(now, "input_wake"),
            // ForceWake in Staged: tear down, go Active.
            (Phase::Staged { .. }, Input::ForceWake) => self.teardown_render(now, "force_wake"),
            // ForceBlank in Staged: tear down, blank via primary mode.
            (Phase::Staged { .. }, Input::ForceBlank) => {
                let r#gen = self.stage_gen;
                let mut effects = vec![Effect::TeardownRender { r#gen }];
                self.current_stage = None;
                effects.push(Effect::LogTransition {
                    from: "staged",
                    to: "blanking",
                    cause: "force_blank",
                });
                effects.append(&mut self.issue_blank(vec![]));
                effects
            }
            // SoftBlank in Staged: tear down the live surface, then enter the
            // ladder from stage 0.
            (Phase::Staged { .. }, Input::SoftBlank) => {
                let r#gen = self.stage_gen;
                let mut effects = vec![Effect::TeardownRender { r#gen }];
                self.current_stage = None;
                effects.push(Effect::LogTransition {
                    from: "staged",
                    to: "entering_ladder",
                    cause: "soft_blank",
                });
                effects.append(&mut self.enter_ladder_stage(0, now, "soft_blank"));
                effects
            }
            // OwnershipChanged in Staged: yield on loss.
            (Phase::Staged { .. }, Input::OwnershipChanged(owns)) => {
                if owns {
                    self.reconcile_ownership_gain(now, "staged")
                } else {
                    self.owned = false;
                    self.teardown_render(now, "ownership_yielded")
                }
            }
            // Stale blank/wake result / render result — ignored.
            (
                Phase::Staged { .. },
                Input::BlankResult { .. } | Input::WakeResult { .. } | Input::RenderResult { .. },
            ) => {
                vec![]
            }
        };

        // Invariant: frozen-Grace state is never observable from a
        // non-Grace phase (Must 2).
        debug_assert!(
            matches!(self.phase, Phase::Grace { .. }) || self.grace_frozen_remaining.is_none(),
            "grace_frozen_remaining ({:?}) must be None outside Grace phase ({:?})",
            self.grace_frozen_remaining,
            self.phase_name()
        );

        if result
            .iter()
            .any(|effect| matches!(effect, Effect::IssueBlank { .. }))
        {
            self.blank_attempt_at = now;
        }
        result
    }

    /// Feed an input and report the lifecycle transition it caused, if any.
    ///
    /// The effect list remains available through [`Self::step`] for callers
    /// that do not need diagnostics; rules-engine observation forwarding uses
    /// this form so transitions are reported at their owning state machine.
    #[must_use]
    pub fn step_with_transition(
        &mut self,
        input: Input,
        now: Tick,
    ) -> (Vec<Effect>, Option<(Phase, Phase)>) {
        self.step_with_observation(input, now, None)
    }

    pub(crate) fn step_with_observation(
        &mut self,
        input: Input,
        now: Tick,
        unobserved_shared: Option<&DisplayId>,
    ) -> (Vec<Effect>, Option<(Phase, Phase)>) {
        let old_phase = self.phase.clone();
        let effects = if let Some(display) = unobserved_shared {
            self.step_unobserved_shared(input, now, display)
        } else {
            self.step(input, now)
        };
        let new_phase = self.phase.clone();
        let transition = (old_phase != new_phase).then_some((old_phase, new_phase));
        (effects, transition)
    }

    fn step_unobserved_shared(
        &mut self,
        input: Input,
        now: Tick,
        display_id: &DisplayId,
    ) -> Vec<Effect> {
        // The phase does not tell whether an unreadable panel is awake.
        let cause = match (&self.phase, input) {
            (_, blank @ (Input::ForceBlank | Input::SoftBlank)) => {
                let mode = if matches!(blank, Input::SoftBlank) {
                    "soft"
                } else {
                    "hard"
                };
                tracing::warn!(event = "manual_blank_refused_unobserved", display = %display_id, mode);
                return vec![];
            }
            (Phase::Active | Phase::Grace { .. }, Input::ZonePresent(true))
                if self.zone_present != Some(true) =>
            {
                self.zone_present = Some(true);
                "presence_unobserved_shared"
            }
            (Phase::Active | Phase::Grace { .. }, Input::ForceWake) => "force_wake",
            (Phase::Active | Phase::Grace { .. }, Input::InputWake) => "input_wake",
            (_, input) => return self.step(input, now),
        };
        self.grace_frozen_remaining = None;
        self.issue_wake(
            vec![Effect::LogTransition {
                from: self.phase_name(),
                to: "waking",
                cause,
            }],
            now,
        )
    }

    /// Return the current phase.
    #[must_use]
    pub fn phase(&self) -> &Phase {
        &self.phase
    }

    /// Return the literal name of the current phase, grep-stable for logging.
    #[must_use]
    pub fn phase_name(&self) -> &'static str {
        match self.phase {
            Phase::Active => "active",
            Phase::Grace { .. } => "grace",
            Phase::Blanking => "blanking",
            Phase::BlankDeferred => "blank_deferred",
            Phase::Blanked => "blanked",
            Phase::Waking => "waking",
            Phase::RenderPending { .. } => "render_pending",
            Phase::Staged { .. } => "staged",
        }
    }

    /// Return the current overlay flags.
    #[must_use]
    pub fn overlays(&self) -> &Overlays {
        &self.overlays
    }

    /// Set or clear the input-wake hold flag.  When `true`,
    /// `enter_active` skips the deferred Grace chain so a render-surface
    /// input wake does not immediately re-blank a vacant room.
    pub fn set_input_wake_hold_active(&mut self, active: bool) {
        self.input_wake_hold_active = active;
    }

    /// Record whether input idle is the reason for the effective vacancy.
    pub(crate) fn set_user_idle(&mut self, idle: bool) {
        self.user_idle = idle;
    }

    /// Return the current command generation counter (for snapshot carry-over).
    #[must_use]
    pub fn cmd_gen(&self) -> u64 {
        self.cmd_gen
    }

    pub(crate) fn phase_for_reload(&self) -> &'static str {
        match self.phase {
            Phase::BlankDeferred if self.last_blank_gen.is_some() => "blanking",
            Phase::BlankDeferred if self.last_blank.is_some() => "blanked",
            _ => self.phase_name(),
        }
    }

    /// Return the active ladder stage when the machine is in [`Phase::Staged`].
    ///
    /// Looks up the stage kind from the machine's configured ladder by the
    /// index carried in the `Staged` phase variant.  Returns `None` for every
    /// other phase (including `RenderPending`, which is a transient state).
    /// Also returns `None` if the index is out of bounds (defensive — should
    /// never happen in normal operation).
    #[must_use]
    pub fn current_stage(&self) -> Option<(usize, StageKind)> {
        if let Phase::Staged { idx, .. } = self.phase {
            self.ladder.get(idx).map(|s| (idx, s.kind))
        } else {
            None
        }
    }

    // ── Private helpers ─────────────────────────────────────────────────────

    /// Reconcile a panel's visible state after this machine gains ownership.
    ///
    /// With no presence reading, an ownership gain does not request a wake
    /// unless an inhibitor or pause holds the display awake.
    /// An active inhibitor/pause overlay is a hold state — the operator's machine is in active use, so ownership gain re-establishes the visible panel with a wake; this is the wake-side mirror of the blank-side freeze.
    fn reconcile_ownership_gain(&mut self, now: Tick, from: &'static str) -> Vec<Effect> {
        self.owned = true;

        if let Phase::Grace { until } = self.phase {
            // The expiry tick may have been consumed while ownership was
            // absent; preserve the original deadline so reacquisition can
            // drive the blank ladder without extending Grace.
            return if self.zone_present == Some(false) {
                vec![Effect::ScheduleTickAt(until)]
            } else {
                vec![]
            };
        }

        if self.zone_present != Some(true)
            && !self.overlays.inhibited
            && self.overlays.paused.is_none()
        {
            return vec![];
        }

        match self.phase {
            Phase::Blanking => {
                self.pending_wake = true;
                vec![]
            }
            Phase::Waking | Phase::Grace { .. } | Phase::BlankDeferred => vec![],
            Phase::RenderPending { .. } | Phase::Staged { .. } => {
                let mut effects = self.teardown_render(now, "ownership_acquired");
                effects.append(&mut self.issue_wake(
                    vec![Effect::LogTransition {
                        from,
                        to: "waking",
                        cause: "ownership_acquired",
                    }],
                    now,
                ));
                effects
            }
            Phase::Active | Phase::Blanked => self.issue_wake(
                vec![Effect::LogTransition {
                    from,
                    to: "waking",
                    cause: "ownership_acquired",
                }],
                now,
            ),
        }
    }

    /// Freeze the grace countdown, capturing the remaining time.
    fn freeze_grace(&mut self, until: std::time::Instant, now: std::time::Instant) {
        if self.grace_frozen_remaining.is_none() {
            // `Instant - Instant` saturates at zero.
            self.grace_frozen_remaining = Some(until - now);
        }
    }

    /// Unfreeze the grace countdown if no freeze sources (inhibitor or pause)
    /// remain active.  Resets `until` to `now + remaining` and schedules a tick.
    fn unfreeze_grace(&mut self, now: Tick) -> Vec<Effect> {
        if self.grace_frozen_remaining.is_none() {
            return vec![];
        }
        if self.overlays.inhibited || self.overlays.paused.is_some() {
            return vec![];
        }
        let remaining = self.grace_frozen_remaining.take().unwrap_or_default();
        let until = Tick(now.0 + remaining);
        self.phase = Phase::Grace { until };
        vec![Effect::ScheduleTickAt(until)]
    }

    /// If paused with a deadline that has passed, auto-resume.
    fn maybe_auto_resume(&mut self, now: Tick) -> Vec<Effect> {
        if let Some(ref ps) = self.overlays.paused
            && let Some(deadline) = ps.until
            && now >= deadline
        {
            self.overlays.paused = None;
            // If in Grace with frozen countdown, unfreeze.
            return self.unfreeze_grace(now);
        }
        vec![]
    }

    /// Enter Active, then immediately chain into Grace if zone is known absent.
    /// All transitions to Active MUST route through this helper so the deferred-
    /// zone-clear chain is never missed.
    fn enter_active(&mut self, now: Tick, cause: &'static str) -> Vec<Effect> {
        self.blank_retry_at = None;
        // Clear any stale frozen-Grace state (Must 2: frozen state must be
        // impossible to observe from any non-Grace phase).
        self.grace_frozen_remaining = None;
        self.stage_dwell_frozen_remaining = None;
        self.scheduled_stage_deadline = None;
        self.current_stage = None;
        let refused = std::mem::take(&mut self.input_lock_single_stage);
        let from = self.phase_name();
        self.phase = Phase::Active;
        let mut effects = vec![Effect::LogTransition {
            from,
            to: "active",
            cause,
        }];
        // If zone is known absent, immediately begin grace — unless an
        // input-wake hold is active (issue #125: hold input-woken displays
        // awake so the operator can type without a blank → type → wake →
        // re-blank loop every grace period).
        if self.zone_present == Some(false) && !self.input_wake_hold_active && !refused {
            effects.append(&mut self.enter_grace(
                now,
                if self.user_idle {
                    "user_idle"
                } else {
                    "deferred_zone_clear"
                },
            ));
        }
        effects
    }

    /// Enter Grace, pre-freezing if any overlay is already active.
    /// Emits `ScheduleTickAt` only when the countdown is live (not frozen).
    fn enter_grace(&mut self, now: Tick, cause: &'static str) -> Vec<Effect> {
        let from = self.phase_name();
        let mut effects = vec![Effect::LogTransition {
            from,
            to: "grace",
            cause,
        }];

        let frozen = self.overlays.inhibited || self.overlays.paused.is_some();
        if frozen {
            // Pre-freeze: capture the full grace period as remaining.
            // The countdown will unfreeze when all overlays clear.
            self.grace_frozen_remaining = Some(self.timings.grace_period);
            // Sentinel `until` — frozen gates ignore Tick so its value is
            // harmless; the real `until` is set on unfreeze.
            let sentinel = Tick(now.0 + self.timings.grace_period);
            self.phase = Phase::Grace { until: sentinel };
        } else {
            // Live countdown — defensive clear of any stale frozen state
            // from a prior Grace period.
            self.grace_frozen_remaining = None;
            let until = Tick(now.0 + self.timings.grace_period);
            self.phase = Phase::Grace { until };
            effects.push(Effect::ScheduleTickAt(until));
        }
        effects
    }

    /// Bump the command generation and emit an `IssueBlank` effect, setting the
    /// phase to `Blanking`.  `prefix` effects (e.g. `LogTransition`) are placed
    /// before the `IssueBlank`.
    fn issue_blank(&mut self, prefix: Vec<Effect>) -> Vec<Effect> {
        self.issue_blank_for_mode(prefix, self.blank_mode)
    }

    /// Bump the command generation and emit an `IssueWake` effect, setting the
    /// phase to `Waking`.  Every entry into Waking also schedules the retry
    /// driver — the machine owns its own exit.
    /// `prefix` effects (e.g. `LogTransition`) are placed before the
    /// `IssueWake`; the `ScheduleTickAt` tail comes last.
    fn issue_wake(&mut self, prefix: Vec<Effect>, now: Tick) -> Vec<Effect> {
        self.cmd_gen = self.cmd_gen.wrapping_add(1);
        let r#gen = self.cmd_gen;
        self.last_wake_gen = Some(r#gen);
        self.phase = Phase::Waking;
        let mut effects = prefix;
        effects.push(Effect::IssueWake { r#gen });
        effects.push(Effect::ScheduleTickAt(Tick(
            now.0 + self.timings.wake_retry_interval,
        )));
        effects
    }

    /// Issue a blank with a specific mode — used for ladder controller stages
    /// whose mode may differ from the primary.
    fn issue_blank_for_mode(&mut self, prefix: Vec<Effect>, mode: BlankMode) -> Vec<Effect> {
        self.phase = Phase::Blanking;
        self.blank_attempt_mode = mode;
        let mut effects = prefix;
        effects.push(self.dispatch_blank());
        effects
    }

    fn dispatch_blank(&mut self) -> Effect {
        self.cmd_gen = self.cmd_gen.wrapping_add(1);
        let r#gen = self.cmd_gen;
        self.last_blank_gen = Some(r#gen);
        self.blank_retry_at = None;
        Effect::IssueBlank {
            r#gen,
            mode: self.blank_attempt_mode,
        }
    }

    fn complete_blank(
        &mut self,
        generation: u64,
        result: Result<(), CmdFailure>,
        now: Tick,
    ) -> Vec<Effect> {
        if self.last_blank_gen != Some(generation) {
            return vec![];
        }
        self.last_blank_gen = None;
        let wake = std::mem::take(&mut self.pending_wake);
        let from = self.phase_name();
        match result {
            Ok(()) => {
                self.last_blank = Some(now);
                if self.phase == Phase::BlankDeferred && !self.owned {
                    self.enter_active(now, "ownership_yielded")
                } else if wake {
                    self.issue_wake(
                        vec![Effect::LogTransition {
                            from,
                            to: "waking",
                            cause: "presence_during_blank",
                        }],
                        now,
                    )
                } else {
                    self.phase = Phase::Blanked;
                    let mut effects = vec![Effect::LogTransition {
                        from,
                        to: "blanked",
                        cause: "blank_succeeded",
                    }];
                    effects.append(&mut self.schedule_stage_tick(now));
                    effects
                }
            }
            Err(failure) if failure.is_blank_deferred() => {
                let mut effects = Vec::new();
                if self.phase != Phase::BlankDeferred {
                    effects.push(Effect::WarnBlankDeferred(failure.error));
                }
                if !self.owned {
                    effects.extend(self.enter_active(now, "ownership_yielded"));
                } else if wake {
                    effects.extend(self.cancel_deferred_blank(now, "presence_during_blank"));
                } else {
                    if self.phase != Phase::BlankDeferred {
                        self.phase = Phase::BlankDeferred;
                        effects.push(Effect::LogTransition {
                            from,
                            to: "blank_deferred",
                            cause: "no_eligible_controller",
                        });
                    }
                    // A zero grace period must not spin on an unavailable controller.
                    let interval = if self.timings.grace_period.is_zero() {
                        crate::config::defaults::BLANK_DEFERRED_RETRY_MIN
                    } else {
                        self.timings.grace_period
                    };
                    let retry_at = Tick(now.0.max(self.blank_attempt_at.0 + interval));
                    self.blank_retry_at = Some(retry_at);
                    effects.push(Effect::ScheduleTickAt(retry_at));
                }
                effects
            }
            Err(_) if self.phase == Phase::BlankDeferred && !self.owned => {
                self.enter_active(now, "ownership_yielded")
            }
            Err(_) if self.phase == Phase::BlankDeferred && wake => self.issue_wake(
                vec![Effect::LogTransition {
                    from,
                    to: "waking",
                    cause: "presence_during_blank",
                }],
                now,
            ),
            Err(_) if self.zone_present == Some(false) && !self.input_lock_single_stage => {
                self.enter_grace(now, "blank_failed_regrace")
            }
            Err(_) => self.enter_active(now, "blank_failed"),
        }
    }

    fn step_blank_deferred(&mut self, input: Input, now: Tick) -> Vec<Effect> {
        match input {
            Input::Tick => {
                let mut effects = self.maybe_auto_resume(now);
                effects.extend(self.retry_deferred_blank(now));
                effects
            }
            Input::InhibitorChanged(inhibited) => {
                self.overlays.inhibited = inhibited;
                self.retry_deferred_blank(now)
            }
            Input::Pause { until } => {
                self.overlays.paused = Some(PauseState { until });
                until.into_iter().map(Effect::ScheduleTickAt).collect()
            }
            Input::Resume => {
                self.overlays.paused = None;
                self.retry_deferred_blank(now)
            }
            Input::ZonePresent(present) => {
                self.zone_present = Some(present);
                if present {
                    self.cancel_deferred_blank(now, "presence_detected")
                } else {
                    vec![]
                }
            }
            Input::InputWake => self.cancel_deferred_blank(now, "input_wake"),
            Input::ForceWake => self.cancel_deferred_blank(now, "force_wake"),
            Input::OwnershipChanged(owns) => {
                self.owned = owns;
                if !owns && self.blank_retry_at.is_some() {
                    self.enter_active(now, "ownership_yielded")
                } else {
                    vec![]
                }
            }
            Input::BlankResult { r#gen, result } => self.complete_blank(r#gen, result, now),
            Input::ForceBlank
            | Input::SoftBlank
            | Input::StageTick { .. }
            | Input::RenderResult { .. }
            | Input::WakeResult { .. } => vec![],
            Input::InputLockRefuseArrival => self.refuse_input_arrival(now),
        }
    }

    fn retry_deferred_blank(&mut self, now: Tick) -> Vec<Effect> {
        if self.owned
            && !self.overlays.inhibited
            && self.overlays.paused.is_none()
            && self.blank_retry_at.is_some_and(|deadline| now >= deadline)
        {
            vec![self.dispatch_blank()]
        } else {
            vec![]
        }
    }

    fn cancel_deferred_blank(&mut self, now: Tick, cause: &'static str) -> Vec<Effect> {
        if self.last_blank_gen.is_some() {
            self.pending_wake = true;
            return vec![];
        }
        self.blank_retry_at = None;
        if self.last_blank.is_some() && self.owned {
            self.issue_wake(
                vec![Effect::LogTransition {
                    from: self.phase_name(),
                    to: "waking",
                    cause,
                }],
                now,
            )
        } else {
            self.enter_active(now, cause)
        }
    }

    // ── Ladder stage helpers ──────────────────────────────────────────────

    fn refuse_input_arrival(&mut self, now: Tick) -> Vec<Effect> {
        self.owned = true;
        let Some(idx) = self
            .ladder
            .iter()
            .position(|stage| stage.kind != StageKind::Controller(BlankMode::PowerOff))
        else {
            return Vec::new();
        };
        self.grace_frozen_remaining = None;
        self.stage_dwell_frozen_remaining = None;
        self.scheduled_stage_deadline = None;
        self.pending_wake = false;
        self.input_lock_single_stage = true;
        self.enter_ladder_stage(idx, now, "input_lock_refused_arrival")
    }

    /// Enter a specific ladder stage.  Bumps `stage_gen`, sets
    /// `current_stage`, and emits the stage's entry effect — `ShowRender`
    /// for render stages, `IssueBlank` via [`Self::issue_blank_for_mode`]
    /// for controller stages.
    ///
    /// When transitioning OUT of a render stage INTO a controller stage,
    /// prepends `TeardownRender` (with the OLD `stage_gen`, captured
    /// before the bump) so the render backend destroys the orphaned
    /// `wl_surface` BEFORE the controller blank fires.  Without this,
    /// the overlay stays mapped on top of the blanked panel.
    fn enter_ladder_stage(&mut self, idx: usize, now: Tick, cause: &'static str) -> Vec<Effect> {
        if idx >= self.ladder.len() {
            return self.enter_active(now, cause);
        }
        let stage = &self.ladder[idx];

        // Detect a render→controller transition BEFORE the bump so the
        // teardown carries the OLD `stage_gen` (the gen the live surface
        // was created under — the convention `teardown_render` /
        // ForceBlank from Staged / RenderPending also follow).
        let prev_was_render = self
            .current_stage
            .and_then(|i| self.ladder.get(i))
            .is_some_and(|s| s.kind.is_render());
        let prev_stage_gen = self.stage_gen;

        self.stage_gen = self.stage_gen.wrapping_add(1);
        let r#gen = self.stage_gen;
        self.current_stage = Some(idx);

        let from = self.phase_name();
        let dest_name = if stage.kind.is_render() {
            "render_pending"
        } else {
            "blanking"
        };
        let mut effects = vec![Effect::LogTransition {
            from,
            to: dest_name,
            cause,
        }];

        if prev_was_render && !stage.kind.is_render() {
            // Render→controller: tear down the orphaned overlay first.
            // Render→render advances reuse the surface (no teardown);
            // controller→controller has nothing to tear down.
            effects.insert(
                0,
                Effect::TeardownRender {
                    r#gen: prev_stage_gen,
                },
            );
        }

        if stage.kind.is_render() {
            self.phase = Phase::RenderPending { idx, r#gen };
            effects.push(Effect::ShowRender {
                r#gen,
                idx,
                kind: stage.kind,
            });
        } else {
            let StageKind::Controller(mode) = stage.kind else {
                unreachable!("non-render stage must be Controller");
            };
            effects.append(&mut self.issue_blank_for_mode(vec![], mode));
        }
        effects
    }

    /// Advance to the next ladder rung, or fall back to Active if terminal.
    fn advance_stage(&mut self, now: Tick, cause: &'static str) -> Vec<Effect> {
        let next_idx = self.current_stage.map_or(0, |i| i + 1);
        if next_idx >= self.ladder.len() {
            return self.enter_active(now, cause);
        }
        self.enter_ladder_stage(next_idx, now, cause)
    }

    /// Advance to the next NON-render stage, skipping all intervening render
    /// stages. Used after a terminal render failure.
    fn advance_to_next_controller(&mut self, now: Tick, cause: &'static str) -> Vec<Effect> {
        if self.input_lock_single_stage {
            return self.teardown_render(now, cause);
        }
        let start = self.current_stage.map_or(0, |i| i + 1);
        for idx in start..self.ladder.len() {
            if !self.ladder[idx].kind.is_render() {
                return self.enter_ladder_stage(idx, now, cause);
            }
        }
        // No controller stages left — total cascade, teardown + Active.
        self.teardown_render(now, cause)
    }

    /// Tear down any active render surface and transition to Active.
    fn teardown_render(&mut self, now: Tick, cause: &'static str) -> Vec<Effect> {
        let r#gen = self.stage_gen;
        let mut effects = vec![Effect::TeardownRender { r#gen }];
        effects.append(&mut self.enter_active(now, cause));
        effects
    }

    /// Schedule a stage-tick for the current stage if it has a dwell.
    fn schedule_stage_tick(&mut self, now: Tick) -> Vec<Effect> {
        if self.input_lock_single_stage {
            return vec![];
        }
        let Some(idx) = self.current_stage else {
            return vec![];
        };
        let Some(dwell) = self.ladder.get(idx).and_then(|s| s.dwell) else {
            // No dwell — no scheduled tick.
            self.scheduled_stage_deadline = None;
            return vec![];
        };
        self.stage_gen = self.stage_gen.wrapping_add(1);
        let r#gen = self.stage_gen;
        let at = Tick(now.0 + dwell);
        self.scheduled_stage_deadline = Some(at);
        vec![Effect::ScheduleStageTickAt { r#gen, at }]
    }

    /// Return true if the stage advance is frozen by inhibitor or pause.
    fn stage_advance_frozen(&self) -> bool {
        self.stage_dwell_frozen_remaining.is_some()
    }

    /// Re-arm the stage tick after unfreezing, using the captured remaining
    /// dwell time.  Bumps `stage_gen` so stale ticks from the frozen
    /// generation are dropped.
    fn rearm_stage_tick(&mut self, now: Tick) -> Vec<Effect> {
        let remaining = self.stage_dwell_frozen_remaining.take().unwrap_or_default();
        let Some(idx) = self.current_stage else {
            return vec![];
        };
        let Some(dwell) = self.ladder.get(idx).and_then(|s| s.dwell) else {
            // Terminal stage — no tick needed, clear the deadline.
            self.scheduled_stage_deadline = None;
            return vec![];
        };
        let effective = remaining.min(dwell);
        self.stage_gen = self.stage_gen.wrapping_add(1);
        let r#gen = self.stage_gen;
        let at = Tick(now.0 + effective);
        self.scheduled_stage_deadline = Some(at);
        vec![Effect::ScheduleStageTickAt { r#gen, at }]
    }
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[allow(unused_must_use, dead_code)]
mod tests {
    use super::*;

    // ── Helpers ─────────────────────────────────────────────────────────────

    /// Create a `Tick` at `offset_ms` milliseconds from now.
    fn t(offset_ms: u64) -> Tick {
        Tick(
            std::time::Instant::now()
                .checked_add(Duration::from_millis(offset_ms))
                .unwrap(),
        )
    }

    /// Create `SmTimings` with the given `grace_period`, using zero-duration
    /// defaults for gates that should not block by default.
    fn timings(grace_ms: u64) -> SmTimings {
        SmTimings {
            grace_period: Duration::from_millis(grace_ms),
            min_blank_time: Duration::from_secs(10),
            min_wake_time: Duration::from_secs(0),
            startup_holdoff: Duration::from_secs(0),
            wake_retry_interval: Duration::from_millis(100),
        }
    }

    /// Create a fresh state machine with the given grace period and a
    /// single controller-stage ladder (`PowerOff`, terminal).
    fn sm(grace_ms: u64) -> DisplayStateMachine {
        DisplayStateMachine::new(
            timings(grace_ms),
            vec![LadderStage {
                kind: StageKind::Controller(BlankMode::PowerOff),
                dwell: None,
            }],
            t(0),
        )
    }

    /// Create a state machine with a custom ladder.
    #[allow(dead_code)]
    fn sm_with_ladder(grace_ms: u64, ladder: Vec<LadderStage>) -> DisplayStateMachine {
        DisplayStateMachine::new(timings(grace_ms), ladder, t(0))
    }

    /// Build a controller stage (no dwell = terminal).
    fn controller_stage(mode: BlankMode) -> LadderStage {
        LadderStage {
            kind: StageKind::Controller(mode),
            dwell: None,
        }
    }

    /// Build a controller stage with a dwell.
    fn controller_stage_dwell(mode: BlankMode, dwell: Duration) -> LadderStage {
        LadderStage {
            kind: StageKind::Controller(mode),
            dwell: Some(dwell),
        }
    }

    #[test]
    fn input_lock_refusal_uses_one_soft_stage_and_accepts_input_wake() {
        let mut machine = sm_with_ladder(
            100,
            vec![
                controller_stage_dwell(BlankMode::BrightnessZero, Duration::from_secs(1)),
                controller_stage(BlankMode::PowerOff),
            ],
        );
        let _ = machine.step(Input::OwnershipChanged(false), t(1));
        let blank = machine.step(Input::InputLockRefuseArrival, t(2));
        let generation = blank
            .iter()
            .find_map(|effect| match effect {
                Effect::IssueBlank {
                    r#gen,
                    mode: BlankMode::BrightnessZero,
                } => Some(*r#gen),
                _ => None,
            })
            .expect("refusal must blank with the first soft mode");
        assert!(
            !blank
                .iter()
                .any(|effect| matches!(effect, Effect::IssueWake { .. }))
        );
        let result = machine.step(
            Input::BlankResult {
                r#gen: generation,
                result: Ok(()),
            },
            t(3),
        );
        assert!(
            !result
                .iter()
                .any(|effect| matches!(effect, Effect::ScheduleStageTickAt { .. })),
            "refusal must never escalate to hardware power-off"
        );
        let wake = machine.step(Input::InputWake, t(4));
        assert!(
            wake.iter()
                .any(|effect| matches!(effect, Effect::IssueWake { .. })),
            "real input must wake a refused arrival normally"
        );
    }

    /// Build a render stage.
    fn render_stage(kind: StageKind, dwell: Option<Duration>) -> LadderStage {
        LadderStage { kind, dwell }
    }

    /// Return the stage generation counter embedded in the first `ShowRender`
    /// effect, if any.
    fn show_render_gen(effects: &[Effect]) -> Option<u64> {
        effects.iter().find_map(|e| {
            if let Effect::ShowRender { r#gen, .. } = e {
                Some(*r#gen)
            } else {
                None
            }
        })
    }

    /// Return the stage generation counter from the machine.
    fn stage_gen(sm: &DisplayStateMachine) -> u64 {
        sm.stage_gen
    }

    /// Assert that `effects` contains exactly one `IssueBlank` with the
    /// expected generation.
    fn assert_issue_blank(effects: &[Effect], expected_gen: u64) {
        let blanks: Vec<_> = effects
            .iter()
            .filter_map(|e| {
                if let Effect::IssueBlank { r#gen, .. } = e {
                    Some(*r#gen)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(
            blanks.len(),
            1,
            "expected exactly 1 IssueBlank, got {}: {effects:?}",
            blanks.len()
        );
        assert_eq!(blanks[0], expected_gen);
    }

    /// Assert that `effects` contains exactly one `IssueWake` with the
    /// expected generation.
    fn assert_issue_wake(effects: &[Effect], expected_gen: u64) {
        let wakes: Vec<_> = effects
            .iter()
            .filter_map(|e| {
                if let Effect::IssueWake { r#gen } = e {
                    Some(*r#gen)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(
            wakes.len(),
            1,
            "expected exactly 1 IssueWake, got {}: {effects:?}",
            wakes.len()
        );
        assert_eq!(wakes[0], expected_gen);
    }

    /// Assert that `effects` contains a `ScheduleTickAt` and return its tick.
    fn get_schedule_tick(effects: &[Effect]) -> Tick {
        for e in effects {
            if let Effect::ScheduleTickAt(tick) = e {
                return *tick;
            }
        }
        panic!("no ScheduleTickAt in effects");
    }

    /// Drive a blank-result round-trip: issue blank, feed result.
    fn drive_blank(sm: &mut DisplayStateMachine, now: Tick, ok: bool) {
        let r#gen = sm.cmd_gen() + 1;
        let effects = sm.step(Input::ForceBlank, now);
        assert_issue_blank(&effects, r#gen);
        let result = if ok {
            Ok(())
        } else {
            Err(crate::types::CmdFailure {
                controller: "test".into(),
                error: "failure".into(),
            })
        };
        let _ = sm.step(Input::BlankResult { r#gen, result }, now);
    }

    /// Drive a wake-result round-trip: issue wake, feed result.
    #[allow(dead_code)]
    fn drive_wake(sm: &mut DisplayStateMachine, now: Tick, ok: bool) {
        let r#gen = sm.cmd_gen() + 1;
        let effects = sm.step(Input::ForceWake, now);
        assert_issue_wake(&effects, r#gen);
        let result = if ok {
            Ok(())
        } else {
            Err(crate::types::CmdFailure {
                controller: "test".into(),
                error: "failure".into(),
            })
        };
        let _ = sm.step(Input::WakeResult { r#gen, result }, now);
    }

    // ── Happy path ──────────────────────────────────────────────────────────

    #[test]
    fn grace_then_blank_happy_path() {
        let t0 = t(0);
        let mut sm = sm(500);

        // Zone clears → Grace.
        let effects = sm.step(Input::ZonePresent(false), t0);
        assert!(matches!(sm.phase(), Phase::Grace { .. }));
        let grace_tick = get_schedule_tick(&effects);
        assert!(grace_tick > t0);

        // Tick at grace expiry → Blanking + IssueBlank.
        let effects = sm.step(Input::Tick, grace_tick);
        assert!(
            matches!(sm.phase(), Phase::Blanking),
            "expected Blanking, got {:?}",
            sm.phase()
        );
        assert_issue_blank(&effects, 1);

        // BlankResult Ok → Blanked.
        let _effects = sm.step(
            Input::BlankResult {
                r#gen: 1,
                result: Ok(()),
            },
            grace_tick,
        );
        assert!(matches!(sm.phase(), Phase::Blanked));
        assert_eq!(sm.phase_name(), "blanked");
    }

    #[test]
    fn presence_during_grace_cancels_blank() {
        let mut sm = sm(500);
        sm.step(Input::ZonePresent(false), t(0));
        assert!(matches!(sm.phase(), Phase::Grace { .. }));

        // Presence returns → Active.
        let effects = sm.step(Input::ZonePresent(true), t(100));
        assert!(matches!(sm.phase(), Phase::Active));

        // LogTransition documents the cause.
        let has_cause = effects.iter().any(|e| {
            matches!(
                e,
                Effect::LogTransition {
                    cause: "presence_during_grace",
                    ..
                }
            )
        });
        assert!(has_cause, "expected presence_during_grace log transition");
    }

    #[test]
    fn wake_is_never_blocked_by_inhibitor_or_pause() {
        let mut sm = sm(500);
        let t0 = t(0);

        // Blank the display.
        drive_blank(&mut sm, t0, true);
        assert!(matches!(sm.phase(), Phase::Blanked));

        // Activate inhibitor and pause.
        sm.step(Input::InhibitorChanged(true), t(100));
        sm.step(
            Input::Pause {
                until: Some(t(5000)),
            },
            t(100),
        );

        // Presence still wakes.
        let effects = sm.step(Input::ZonePresent(true), t(100));
        assert!(matches!(sm.phase(), Phase::Waking));
        assert_issue_wake(&effects, sm.cmd_gen());
    }

    #[test]
    fn min_wake_dwell_defers_reblank() {
        let mut sm = DisplayStateMachine::new(
            SmTimings {
                grace_period: Duration::from_millis(100),
                min_blank_time: Duration::from_secs(10),
                min_wake_time: Duration::from_millis(500),
                startup_holdoff: Duration::from_secs(0),
                wake_retry_interval: Duration::from_secs(60),
            },
            vec![LadderStage {
                kind: StageKind::Controller(BlankMode::PowerOff),
                dwell: None,
            }],
            t(0),
        );

        // Blank, then wake.
        let t_blank = t(0);
        drive_blank(&mut sm, t_blank, true);
        assert!(matches!(sm.phase(), Phase::Blanked));
        let t_wake = t(50);
        let effects = sm.step(Input::ZonePresent(true), t_wake);
        assert_issue_wake(&effects, sm.cmd_gen());
        sm.step(
            Input::WakeResult {
                r#gen: sm.cmd_gen(),
                result: Ok(()),
            },
            t_wake,
        );
        assert!(matches!(sm.phase(), Phase::Active));

        // Immediately zone clears — grace starts.
        let t_clear = t(100);
        let effects = sm.step(Input::ZonePresent(false), t_clear);
        assert!(matches!(sm.phase(), Phase::Grace { .. }));
        let grace_tick = get_schedule_tick(&effects);

        // Tick at grace expiry — min_wake_dwell blocks (only 50ms since wake,
        // but min_wake_time is 500ms).
        let effects = sm.step(Input::Tick, grace_tick);
        // Should still be in Grace (blocked), with a reschedule.
        assert!(
            matches!(sm.phase(), Phase::Grace { .. }),
            "expected Grace, got {:?}",
            sm.phase()
        );
        let reschedule = get_schedule_tick(&effects);
        assert!(reschedule > grace_tick);

        // Later tick past the dwell → blank proceeds.
        let effects = sm.step(Input::Tick, reschedule);
        assert!(matches!(sm.phase(), Phase::Blanking));
        assert_issue_blank(&effects, sm.cmd_gen());
    }

    #[test]
    fn startup_holdoff_blocks_first_blank_only() {
        let mut sm = DisplayStateMachine::new(
            SmTimings {
                grace_period: Duration::from_millis(100),
                min_blank_time: Duration::from_secs(10),
                min_wake_time: Duration::from_secs(0),
                startup_holdoff: Duration::from_secs(1),
                wake_retry_interval: Duration::from_secs(60),
            },
            vec![LadderStage {
                kind: StageKind::Controller(BlankMode::PowerOff),
                dwell: None,
            }],
            t(0),
        );

        // Zone clears immediately.
        let effects = sm.step(Input::ZonePresent(false), t(0));
        let grace_tick = get_schedule_tick(&effects);

        // Tick at grace expiry — startup holdoff blocks.
        let effects = sm.step(Input::Tick, grace_tick);
        assert!(matches!(sm.phase(), Phase::Grace { .. }));
        let reschedule = get_schedule_tick(&effects);

        // Tick past holdoff — blank proceeds.
        let effects = sm.step(Input::Tick, reschedule);
        assert!(matches!(sm.phase(), Phase::Blanking));
        let blank_gen = sm.cmd_gen();
        assert_issue_blank(&effects, blank_gen);

        // Complete blank → wake → zone clears again.
        sm.step(
            Input::BlankResult {
                r#gen: blank_gen,
                result: Ok(()),
            },
            reschedule,
        );
        let effects = sm.step(Input::ZonePresent(true), reschedule);
        let wake_gen = sm.cmd_gen();
        assert_issue_wake(&effects, wake_gen);
        sm.step(
            Input::WakeResult {
                r#gen: wake_gen,
                result: Ok(()),
            },
            reschedule,
        );
        assert!(matches!(sm.phase(), Phase::Active));

        // Second zone clear → grace → tick → blank proceeds immediately
        // (startup holdoff no longer applies).
        let t2 = t(2000);
        let effects = sm.step(Input::ZonePresent(false), t2);
        let grace_tick2 = get_schedule_tick(&effects);
        let _effects = sm.step(Input::Tick, grace_tick2);
        assert!(
            matches!(sm.phase(), Phase::Blanking),
            "second blank should not be blocked by startup holdoff"
        );
    }

    #[test]
    fn pause_freezes_grace_but_not_waking() {
        let mut sm = sm(500);
        let t0 = t(0);

        // Enter Grace.
        sm.step(Input::ZonePresent(false), t0);
        assert!(matches!(sm.phase(), Phase::Grace { .. }));

        // Pause — freezes countdown.
        sm.step(Input::Pause { until: None }, t(100));
        assert!(sm.overlays().paused.is_some());

        // Tick past grace — ignored (frozen).
        let effects = sm.step(Input::Tick, t(600));
        assert!(matches!(sm.phase(), Phase::Grace { .. }));
        assert_eq!(effects, Vec::<Effect>::new());

        // But wake path is unaffected: ForceWake in Grace goes to Active,
        // then chains into Grace because zone is still absent (Should).
        let _effects = sm.step(Input::ForceWake, t(600));
        assert!(
            matches!(sm.phase(), Phase::Grace { .. }),
            "ForceWake in Grace with absent zone should re-chain to Grace"
        );
    }

    #[test]
    fn pause_with_deadline_auto_resumes() {
        let t0 = t(0);
        let deadline = t(800);
        let mid = t(500);
        let mut sm = sm(500);

        // Pause with deadline.
        let effects = sm.step(
            Input::Pause {
                until: Some(deadline),
            },
            t0,
        );
        assert!(sm.overlays().paused.is_some());
        // Should have scheduled a tick at the deadline.
        let scheduled = get_schedule_tick(&effects);
        assert_eq!(scheduled, deadline);

        // Tick before deadline — still paused.
        let _effects = sm.step(Input::Tick, mid);
        assert!(sm.overlays().paused.is_some());

        // Tick at deadline — auto-resume.
        let _effects = sm.step(Input::Tick, deadline);
        assert!(sm.overlays().paused.is_none());
    }

    #[test]
    fn force_blank_bypasses_grace_but_presence_still_wakes() {
        let mut sm = sm(500);
        sm.step(Input::ZonePresent(false), t(0));
        assert!(matches!(sm.phase(), Phase::Grace { .. }));

        // ForceBlank → Blanking immediately.
        let effects = sm.step(Input::ForceBlank, t(100));
        assert!(matches!(sm.phase(), Phase::Blanking));
        let blank_gen = sm.cmd_gen();
        assert_issue_blank(&effects, blank_gen);

        // Presence arrives during blanking → deferred wake.
        sm.step(Input::ZonePresent(true), t(150));
        assert!(matches!(sm.phase(), Phase::Blanking));

        // Blank completes → wakes immediately.
        let _effects = sm.step(
            Input::BlankResult {
                r#gen: blank_gen,
                result: Ok(()),
            },
            t(200),
        );
        assert!(matches!(sm.phase(), Phase::Waking));
    }

    #[test]
    fn failed_wake_reissues_on_tick_without_presence_edge() {
        let mut sm = sm(500);
        let t0 = t(0);

        // Drive to Blanked.
        drive_blank(&mut sm, t0, true);
        assert!(matches!(sm.phase(), Phase::Blanked));

        // Presence wakes.
        let effects = sm.step(Input::ZonePresent(true), t(100));
        assert_issue_wake(&effects, 2); // gen1 was blank, gen2 is wake
        let wake_gen = 2;

        // Wake fails — immediately re-issues gen3 (Must 2).
        let effects = sm.step(
            Input::WakeResult {
                r#gen: wake_gen,
                result: Err(crate::types::CmdFailure {
                    controller: "test".into(),
                    error: "fail".into(),
                }),
            },
            t(150),
        );
        assert!(matches!(sm.phase(), Phase::Waking));
        assert_issue_wake(&effects, 3); // immediate re-issue
        let retry_at = get_schedule_tick(&effects);

        // Tick fires — re-issues wake with gen4.
        let effects = sm.step(Input::Tick, retry_at);
        assert!(matches!(sm.phase(), Phase::Waking));
        assert_issue_wake(&effects, 4);
    }

    #[test]
    fn soft_blank_while_waking_preserves_failed_wake_retry_driver() {
        let mut sm = sm(500);
        drive_blank(&mut sm, t(0), true);
        let effects = sm.step(Input::ZonePresent(true), t(100));
        assert_issue_wake(&effects, 2);
        assert_eq!(sm.step(Input::SoftBlank, t(110)), Vec::<Effect>::new());
        let effects = sm.step(
            Input::WakeResult {
                r#gen: 2,
                result: Err(crate::types::CmdFailure {
                    controller: "test".into(),
                    error: "fail".into(),
                }),
            },
            t(120),
        );
        assert!(matches!(sm.phase(), Phase::Waking));
        assert_issue_wake(&effects, 3);
    }

    #[test]
    fn stale_generation_result_is_ignored() {
        let mut sm = sm(500);
        let t0 = t(0);

        // Drive to Blanked.
        drive_blank(&mut sm, t0, true);
        assert!(matches!(sm.phase(), Phase::Blanked));

        // Issue wake gen=2.
        sm.step(Input::ZonePresent(true), t(100));
        assert!(matches!(sm.phase(), Phase::Waking));

        // Deliver WakeResult with gen=1 (the old blank gen) — should be ignored.
        let effects = sm.step(
            Input::WakeResult {
                r#gen: 1,
                result: Ok(()),
            },
            t(150),
        );
        assert!(
            matches!(sm.phase(), Phase::Waking),
            "stale gen should not change phase"
        );
        assert_eq!(
            effects,
            Vec::<Effect>::new(),
            "stale gen should produce no effects"
        );
    }

    #[test]
    fn presence_during_blanking_wakes_after_blank_result() {
        let t0 = t(0);
        let mut sm = sm(500);

        // Start blanking.
        let effects = sm.step(Input::ZonePresent(false), t0);
        let grace_tick = get_schedule_tick(&effects);
        let _effects = sm.step(Input::Tick, grace_tick); // → Blanking
        assert!(matches!(sm.phase(), Phase::Blanking));

        // Presence arrives during blanking.
        let mid = Tick(grace_tick.0 + Duration::from_millis(50));
        let _effects = sm.step(Input::ZonePresent(true), mid);
        assert!(matches!(sm.phase(), Phase::Blanking));

        // BlankResult Ok → transitions to Waking (not Blanked).
        let later = Tick(mid.0 + Duration::from_millis(50));
        let effects = sm.step(
            Input::BlankResult {
                r#gen: 1,
                result: Ok(()),
            },
            later,
        );
        assert!(
            matches!(sm.phase(), Phase::Waking),
            "expected Waking, got {:?}",
            sm.phase()
        );
        // Verify the transition log shows the pending_wake path.
        let has_waking = effects.iter().any(|e| {
            matches!(
                e,
                Effect::LogTransition {
                    to: "waking",
                    cause: "presence_during_blank",
                    ..
                }
            )
        });
        assert!(has_waking, "expected presence_during_blank transition");
    }

    #[test]
    fn zone_clear_during_waking_completes_wake_first() {
        let mut sm = sm(500);
        let t0 = t(0);

        // Drive to Blanked, then wake.
        drive_blank(&mut sm, t0, true);
        sm.step(Input::ZonePresent(true), t(100));
        assert!(matches!(sm.phase(), Phase::Waking));
        let wake_gen = sm.cmd_gen();

        // Zone clears during waking — recorded but does not interrupt.
        sm.step(Input::ZonePresent(false), t(150));
        assert!(matches!(sm.phase(), Phase::Waking));

        // Wake completes → Active → immediately Grace (deferred_zone_clear).
        let effects = sm.step(
            Input::WakeResult {
                r#gen: wake_gen,
                result: Ok(()),
            },
            t(200),
        );
        assert!(matches!(sm.phase(), Phase::Grace { .. }));
        let has_deferred = effects.iter().any(|e| {
            matches!(
                e,
                Effect::LogTransition {
                    cause: "deferred_zone_clear",
                    ..
                }
            )
        });
        assert!(has_deferred, "expected deferred_zone_clear transition");
    }

    #[test]
    fn inhibitor_freezes_and_unfreezes_grace() {
        let mut sm = sm(500);
        let t0 = t(0);

        // Enter Grace.
        sm.step(Input::ZonePresent(false), t0);
        assert!(matches!(sm.phase(), Phase::Grace { .. }));

        // Inhibitor activates — freezes countdown.
        sm.step(Input::InhibitorChanged(true), t(200));
        assert!(sm.overlays().inhibited);

        // Tick past original expiry — ignored.
        let effects = sm.step(Input::Tick, t(600));
        assert!(matches!(sm.phase(), Phase::Grace { .. }));
        assert_eq!(effects, Vec::<Effect>::new());

        // Inhibitor deactivates — unfreezes with remaining time, schedules tick.
        let effects = sm.step(Input::InhibitorChanged(false), t(800));
        let reschedule = get_schedule_tick(&effects);
        // Remaining was ~300ms (500 - 200), so reschedule ≈ t(1100).
        assert!(reschedule > t(800));
    }

    #[test]
    fn blank_result_err_returns_to_active() {
        let t0 = t(0);
        let mut sm = sm(500);

        // Start blanking.
        let effects = sm.step(Input::ZonePresent(false), t0);
        let grace_tick = get_schedule_tick(&effects);
        let _effects = sm.step(Input::Tick, grace_tick); // → Blanking
        assert!(matches!(sm.phase(), Phase::Blanking));
        let blank_gen = 1;

        // Blank fails — zone is absent, so re-enters Grace directly (Must 3).
        let later = Tick(grace_tick.0 + Duration::from_millis(100));
        let effects = sm.step(
            Input::BlankResult {
                r#gen: blank_gen,
                result: Err(crate::types::CmdFailure {
                    controller: "test".into(),
                    error: "fail".into(),
                }),
            },
            later,
        );
        assert!(
            matches!(sm.phase(), Phase::Grace { .. }),
            "expected Grace (zone absent), got {:?}",
            sm.phase()
        );
        let has_regrace = effects.iter().any(|e| {
            matches!(
                e,
                Effect::LogTransition {
                    cause: "blank_failed_regrace",
                    ..
                }
            )
        });
        assert!(has_regrace, "expected blank_failed_regrace transition");
    }

    /// Must 3 alternate: blank fails while presence returned → Active.
    #[test]
    fn blank_result_err_goes_active_when_present() {
        let t0 = t(0);
        let mut sm = sm(500);

        // Start blanking, but presence returns.
        let effects = sm.step(Input::ZonePresent(false), t0);
        let grace_tick = get_schedule_tick(&effects);
        let _effects = sm.step(Input::Tick, grace_tick); // → Blanking
        sm.step(
            Input::ZonePresent(true),
            Tick(grace_tick.0 + Duration::from_millis(50)),
        );

        let blank_gen = 1;
        let later = Tick(grace_tick.0 + Duration::from_millis(100));
        let effects = sm.step(
            Input::BlankResult {
                r#gen: blank_gen,
                result: Err(crate::types::CmdFailure {
                    controller: "test".into(),
                    error: "fail".into(),
                }),
            },
            later,
        );
        assert!(
            matches!(sm.phase(), Phase::Active),
            "expected Active (presence returned), got {:?}",
            sm.phase()
        );
        let has_bf = effects.iter().any(|e| {
            matches!(
                e,
                Effect::LogTransition {
                    cause: "blank_failed",
                    ..
                }
            )
        });
        assert!(has_bf, "expected blank_failed transition");
    }

    #[test]
    fn phase_name_literal_values_pinned() {
        let s = sm(500);
        assert_eq!(s.phase_name(), "active");

        let mut s = sm(500);
        s.step(Input::ZonePresent(false), t(0));
        assert_eq!(s.phase_name(), "grace");

        let mut s = sm(500);
        s.step(Input::ForceBlank, t(0));
        assert_eq!(s.phase_name(), "blanking");

        // Drive to Blanked.
        let mut s = sm(500);
        drive_blank(&mut s, t(0), true);
        assert_eq!(s.phase_name(), "blanked");

        // Drive to Waking.
        let mut s = sm(500);
        drive_blank(&mut s, t(0), true);
        s.step(Input::ZonePresent(true), t(100));
        assert_eq!(s.phase_name(), "waking");

        // Drive to RenderPending.
        let mut s = sm_with_ladder(
            500,
            vec![LadderStage {
                kind: StageKind::RenderBlack,
                dwell: Some(Duration::from_secs(30)),
            }],
        );
        s.step(Input::ZonePresent(false), t(0));
        s.step(Input::Tick, t(550));
        assert_eq!(s.phase_name(), "render_pending");

        // Drive to Staged via RenderResult(Ok).
        let mut s = sm_with_ladder(
            500,
            vec![LadderStage {
                kind: StageKind::RenderBlack,
                dwell: Some(Duration::from_secs(30)),
            }],
        );
        s.step(Input::ZonePresent(false), t(0));
        let effects = s.step(Input::Tick, t(550));
        let r#gen = effects
            .iter()
            .find_map(|e| {
                if let Effect::ShowRender { r#gen, .. } = e {
                    Some(*r#gen)
                } else {
                    None
                }
            })
            .expect("expected ShowRender");
        s.step(
            Input::RenderResult {
                r#gen,
                result: Ok(()),
            },
            t(600),
        );
        assert_eq!(s.phase_name(), "staged");
    }

    #[test]
    fn restore_carries_over_cmd_gen_and_phase() {
        let (sm, _effects) = DisplayStateMachine::restore(
            timings(500),
            vec![LadderStage {
                kind: StageKind::Controller(BlankMode::ScreenOffAudioOn),
                dwell: None,
            }],
            Phase::Blanked,
            42,
            t(0),
        );
        assert_eq!(sm.cmd_gen(), 42);
        assert_eq!(sm.phase_name(), "blanked");
        // Runtime state is reset.
        assert!(!sm.overlays().inhibited);
        assert!(sm.overlays().paused.is_none());
    }

    #[test]
    fn restore_into_waking_emits_schedule_tick() {
        let (_sm, effects) = DisplayStateMachine::restore(
            timings(500),
            vec![LadderStage {
                kind: StageKind::Controller(BlankMode::PowerOff),
                dwell: None,
            }],
            Phase::Waking,
            7,
            t(0),
        );
        // Restoring into Waking must own its exit driver.
        let has_schedule = effects
            .iter()
            .any(|e| matches!(e, Effect::ScheduleTickAt(_)));
        assert!(has_schedule, "restore into Waking must emit ScheduleTickAt");
    }

    #[test]
    fn restore_into_grace_emits_schedule_tick() {
        let (_sm, effects) = DisplayStateMachine::restore(
            timings(500),
            vec![LadderStage {
                kind: StageKind::Controller(BlankMode::PowerOff),
                dwell: None,
            }],
            Phase::Grace { until: t(500) },
            0,
            t(0),
        );
        // Restoring into Grace (not frozen — overlays are reset) must own its
        // exit driver.
        let has_schedule = effects
            .iter()
            .any(|e| matches!(e, Effect::ScheduleTickAt(_)));
        assert!(has_schedule, "restore into Grace must emit ScheduleTickAt");
    }

    // ── Must-breaking-sequence unit tests ─────────────────────────────────

    /// Must 1: every entry into Waking schedules the retry driver.
    /// Breaking sequence: `ForceBlank` → `ZonePresent(true)` during `Blanking` →
    /// `BlankResult{Ok}` → `Waking` via `pending_wake`. `IssueWake` MUST be
    /// accompanied by `ScheduleTickAt`.
    #[test]
    fn must1_waking_entry_schedules_retry_driver() {
        let t0 = t(0);
        let mut sm = sm(500);

        // ForceBlank from Active.
        let effects = sm.step(Input::ForceBlank, t0);
        let blank_gen = sm.cmd_gen();
        assert_issue_blank(&effects, blank_gen);

        // Presence arrives during blanking.
        let t1 = Tick(t0.0 + Duration::from_millis(50));
        sm.step(Input::ZonePresent(true), t1);

        // BlankResult Ok → Waking via pending_wake.
        let t2 = Tick(t0.0 + Duration::from_millis(100));
        let effects = sm.step(
            Input::BlankResult {
                r#gen: blank_gen,
                result: Ok(()),
            },
            t2,
        );
        assert!(matches!(sm.phase(), Phase::Waking));
        // The effects batch MUST contain both IssueWake and ScheduleTickAt.
        let has_wake = effects
            .iter()
            .any(|e| matches!(e, Effect::IssueWake { .. }));
        let has_tick = effects
            .iter()
            .any(|e| matches!(e, Effect::ScheduleTickAt(_)));
        assert!(has_wake, "Must 1: Waking entry must emit IssueWake");
        assert!(
            has_tick,
            "Must 1: Waking entry must own its exit driver via ScheduleTickAt"
        );
    }

    /// Must 2: `WakeResult(Err)` immediately re-issues `IssueWake` + `ScheduleTickAt`.
    #[test]
    fn must2_wake_fail_immediately_reissues() {
        let t0 = t(0);
        let mut sm = sm(500);

        // Drive to Blanked, then wake.
        drive_blank(&mut sm, t0, true);
        let _effects = sm.step(Input::ZonePresent(true), t(100));
        let wake_gen = sm.cmd_gen();

        // Wake fails → must emit IssueWake with fresh gen + ScheduleTickAt.
        let effects = sm.step(
            Input::WakeResult {
                r#gen: wake_gen,
                result: Err(crate::types::CmdFailure {
                    controller: "test".into(),
                    error: "fail".into(),
                }),
            },
            t(150),
        );
        assert!(matches!(sm.phase(), Phase::Waking));
        let has_wake = effects
            .iter()
            .any(|e| matches!(e, Effect::IssueWake { .. }));
        let has_tick = effects
            .iter()
            .any(|e| matches!(e, Effect::ScheduleTickAt(_)));
        assert!(
            has_wake,
            "Must 2: WakeResult(Err) must re-issue IssueWake immediately"
        );
        assert!(
            has_tick,
            "Must 2: WakeResult(Err) must schedule retry tick immediately"
        );
    }

    /// Must 3: BlankResult(Err) with absent zone re-enters Grace directly.
    #[test]
    fn must3_blank_fail_absent_zone_regraces() {
        let t0 = t(0);
        let mut sm = sm(500);

        // Enter Blanking.
        let effects = sm.step(Input::ZonePresent(false), t0);
        let grace_tick = get_schedule_tick(&effects);
        sm.step(Input::Tick, grace_tick);
        assert!(matches!(sm.phase(), Phase::Blanking));

        // Blank fails, zone is absent → must enter Grace with ScheduleTickAt.
        let later = Tick(grace_tick.0 + Duration::from_millis(100));
        let effects = sm.step(
            Input::BlankResult {
                r#gen: 1,
                result: Err(crate::types::CmdFailure {
                    controller: "test".into(),
                    error: "fail".into(),
                }),
            },
            later,
        );
        assert!(
            matches!(sm.phase(), Phase::Grace { .. }),
            "Must 3: blank fail + absent zone must regrace"
        );
        let has_tick = effects
            .iter()
            .any(|e| matches!(e, Effect::ScheduleTickAt(_)));
        assert!(
            has_tick,
            "Must 3: blank-fail regrace must own its exit driver via ScheduleTickAt"
        );
    }

    /// Must 4: inhibitor active BEFORE Grace entry → pre-frozen countdown.
    #[test]
    fn must4_inhibitor_before_grace_prefreezes() {
        let t0 = t(0);
        let mut sm = sm(500);

        // Activate inhibitor first.
        sm.step(Input::InhibitorChanged(true), t0);
        assert!(sm.overlays().inhibited);

        // Zone clears → Grace should be pre-frozen (no ScheduleTickAt).
        let effects = sm.step(Input::ZonePresent(false), t(100));
        assert!(matches!(sm.phase(), Phase::Grace { .. }));
        let has_tick = effects
            .iter()
            .any(|e| matches!(e, Effect::ScheduleTickAt(_)));
        assert!(
            !has_tick,
            "Must 4: pre-frozen Grace must NOT emit ScheduleTickAt"
        );

        // Tick past grace — ignored (frozen).
        let effects = sm.step(Input::Tick, t(700));
        assert!(matches!(sm.phase(), Phase::Grace { .. }));
        assert_eq!(effects, Vec::<Effect>::new());

        // Inhibitor deactivates — unfreezes with full grace period.
        let effects = sm.step(Input::InhibitorChanged(false), t(800));
        let has_tick = effects
            .iter()
            .any(|e| matches!(e, Effect::ScheduleTickAt(_)));
        assert!(
            has_tick,
            "Must 4: uninhibitor must schedule the unfrozen grace tick"
        );
    }

    /// Must 1 (round 2): pause auto-resume must not use the stale deadline.
    /// Seq: Grace until t500 → Pause{until:t800}@t100 freezes (remaining 400)
    /// → Tick@t800 unfreezes → must NOT issue blank on the stale t500
    /// deadline; blank must fire at ~t1200 on the rescheduled tick.
    #[test]
    fn pause_auto_resume_does_not_use_stale_deadline() {
        let t0 = t(0);
        let mut sm = DisplayStateMachine::new(
            SmTimings {
                grace_period: Duration::from_millis(500),
                min_blank_time: Duration::from_secs(10),
                min_wake_time: Duration::from_secs(0),
                startup_holdoff: Duration::from_secs(0),
                wake_retry_interval: Duration::from_millis(100),
            },
            vec![LadderStage {
                kind: StageKind::Controller(BlankMode::PowerOff),
                dwell: None,
            }],
            t0,
        );

        // Enter Grace at t0 (until=t500).
        let _effects = sm.step(Input::ZonePresent(false), t0);
        assert!(matches!(sm.phase(), Phase::Grace { .. }));

        // Pause at t100 with deadline t800 → freezes countdown.
        let t_pause = Tick(t0.0 + Duration::from_millis(100));
        sm.step(
            Input::Pause {
                until: Some(Tick(t0.0 + Duration::from_millis(800))),
            },
            t_pause,
        );

        // Tick at t800 — auto-resume unfreezes. Must NOT issue blank.
        let t800 = Tick(t0.0 + Duration::from_millis(800));
        let effects = sm.step(Input::Tick, t800);

        // No IssueBlank (stale deadline check).
        let has_blank = effects
            .iter()
            .any(|e| matches!(e, Effect::IssueBlank { .. }));
        assert!(
            !has_blank,
            "Must 1: stale deadline must not trigger IssueBlank"
        );

        // Phase should still be Grace (unfrozen with new until).
        assert!(
            matches!(sm.phase(), Phase::Grace { .. }),
            "Must 1: should still be in Grace after unfreeze"
        );

        // The rescheduled tick (~t1200 = t800 + 400 remaining) should fire
        // and produce a blank.
        let reschedule = get_schedule_tick(&effects);
        let effects = sm.step(Input::Tick, reschedule);
        let has_blank = effects
            .iter()
            .any(|e| matches!(e, Effect::IssueBlank { .. }));
        assert!(has_blank, "Must 1: blank must fire on the rescheduled tick");
    }

    /// Must 2 (round 2): frozen-Grace state cleared on presence exit.
    /// Seq: Grace → freeze → ZonePresent(true) → Active (frozen leaked)
    /// → inhibitor clears → later ZonePresent(false) → second Grace must
    /// blank normally at its expiry (not frozen-ignored).
    #[test]
    fn frozen_grace_state_cleared_on_presence_exit() {
        let t0 = t(0);
        let mut sm = DisplayStateMachine::new(
            SmTimings {
                grace_period: Duration::from_millis(300),
                min_blank_time: Duration::from_secs(10),
                min_wake_time: Duration::from_secs(0),
                startup_holdoff: Duration::from_secs(0),
                wake_retry_interval: Duration::from_millis(100),
            },
            vec![LadderStage {
                kind: StageKind::Controller(BlankMode::PowerOff),
                dwell: None,
            }],
            t0,
        );

        // Enter Grace, then freeze via inhibitor.
        let _effects = sm.step(Input::ZonePresent(false), t0);
        assert!(matches!(sm.phase(), Phase::Grace { .. }));
        let t1 = Tick(t0.0 + Duration::from_millis(50));
        sm.step(Input::InhibitorChanged(true), t1);

        // Presence returns — exits Grace.  frozen_remaining must be cleared.
        let t2 = Tick(t0.0 + Duration::from_millis(100));
        sm.step(Input::ZonePresent(true), t2);
        assert!(matches!(sm.phase(), Phase::Active));

        // Inhibitor clears (no-op for Grace since we're in Active).
        let t3 = Tick(t0.0 + Duration::from_millis(150));
        sm.step(Input::InhibitorChanged(false), t3);

        // Zone clears again — second Grace must be live, not frozen.
        let t4 = Tick(t0.0 + Duration::from_millis(200));
        let effects = sm.step(Input::ZonePresent(false), t4);
        let grace_tick2 = get_schedule_tick(&effects);

        // Tick at expiry — must blank (not frozen-ignored).
        let _effects = sm.step(Input::Tick, grace_tick2);
        assert!(
            matches!(sm.phase(), Phase::Blanking),
            "Must 2: second Grace must blank at expiry, got {:?}",
            sm.phase()
        );
    }

    /// Should (concurred): `ForceWake` in Grace re-chains when zone absent.
    #[test]
    fn force_wake_in_grace_rechains_when_zone_absent() {
        let t0 = t(0);
        let mut sm = sm(500);

        // Zone absent → Grace.
        sm.step(Input::ZonePresent(false), t0);
        assert!(matches!(sm.phase(), Phase::Grace { .. }));

        // ForceWake → Active → immediately Grace (zone still absent).
        let effects = sm.step(Input::ForceWake, t(200));
        assert!(
            matches!(sm.phase(), Phase::Grace { .. }),
            "ForceWake in Grace with absent zone should re-chain to Grace"
        );
        let has_tick = effects
            .iter()
            .any(|e| matches!(e, Effect::ScheduleTickAt(_)));
        assert!(
            has_tick,
            "re-chained Grace must own its exit driver via ScheduleTickAt"
        );
    }

    #[test]
    fn ownership_gain_active_present_reissues_wake_for_peer_blanked_panel() {
        let mut sm = sm(500);
        sm.step(Input::ZonePresent(true), t(0));
        sm.step(Input::OwnershipChanged(false), t(10));

        let effects = sm.step(Input::OwnershipChanged(true), t(20));

        assert_eq!(
            effects
                .iter()
                .filter(|effect| matches!(effect, Effect::IssueWake { .. }))
                .count(),
            1,
            "ownership gain while present must reissue wake, got {effects:?}"
        );
    }

    #[test]
    fn ownership_gain_blanked_present_wakes_stranded_panel() {
        let mut sm = sm(500);
        sm.step(Input::ZonePresent(false), t(0));
        let effects = sm.step(Input::Tick, t(500));
        let blank_gen = match effects.as_slice() {
            [
                Effect::LogTransition { .. },
                Effect::IssueBlank { r#gen, .. },
            ] => *r#gen,
            other => panic!("expected blank effects, got {other:?}"),
        };
        sm.step(
            Input::BlankResult {
                r#gen: blank_gen,
                result: Ok(()),
            },
            t(510),
        );
        sm.step(Input::OwnershipChanged(false), t(520));
        sm.step(Input::ZonePresent(true), t(530));

        let effects = sm.step(Input::OwnershipChanged(true), t(540));

        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::IssueWake { .. })),
            "ownership gain must wake a panel blanked by a peer, got {effects:?}"
        );
    }

    #[test]
    fn ownership_gain_during_grace_does_not_wake() {
        let mut sm = sm(500);
        sm.step(Input::ZonePresent(false), t(0));
        sm.step(Input::OwnershipChanged(false), t(10));

        let effects = sm.step(Input::OwnershipChanged(true), t(20));

        assert!(
            !effects.iter().any(|effect| matches!(
                effect,
                Effect::IssueWake { .. } | Effect::IssueBlank { .. } | Effect::ShowRender { .. }
            )),
            "Grace must not wake or blank on gain, got {effects:?}"
        );
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::ScheduleTickAt(_)))
        );
    }

    #[test]
    fn ownership_gain_after_consumed_grace_tick_rearms_blank() {
        let mut sm = sm(500);
        let deadline = get_schedule_tick(&sm.step(Input::ZonePresent(false), t(0)));
        sm.step(Input::OwnershipChanged(false), t(10));

        let expired_unowned = sm.step(Input::Tick, t(500));
        assert_eq!(expired_unowned, Vec::<Effect>::new());
        assert_eq!(sm.phase_name(), "grace");

        let rearmed = sm.step(Input::OwnershipChanged(true), t(510));
        assert_eq!(get_schedule_tick(&rearmed), deadline);

        let effects = sm.step(Input::Tick, t(510));
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::IssueBlank { .. })),
            "re-armed Grace must enter the blank ladder, got {effects:?}"
        );
        assert_eq!(sm.phase_name(), "blanking");
    }

    #[test]
    fn ownership_gain_after_presence_returns_does_not_blank() {
        let mut sm = sm(500);
        sm.step(Input::ZonePresent(false), t(0));
        sm.step(Input::OwnershipChanged(false), t(10));
        sm.step(Input::Tick, t(500));
        sm.step(Input::ZonePresent(true), t(510));

        let gain = sm.step(Input::OwnershipChanged(true), t(520));
        assert!(
            !gain.iter().any(|effect| matches!(
                effect,
                Effect::IssueBlank { .. } | Effect::ShowRender { .. }
            )),
            "presence must prevent blanking on ownership gain, got {gain:?}"
        );

        let later = sm.step(Input::Tick, t(600));
        assert!(
            !later.iter().any(|effect| matches!(
                effect,
                Effect::IssueBlank { .. } | Effect::ShowRender { .. }
            )),
            "presence must prevent blanking after ownership gain, got {later:?}"
        );
    }

    #[test]
    fn ownership_gain_active_zone_unknown_does_not_wake() {
        let mut sm = sm(500);
        sm.step(Input::OwnershipChanged(false), t(10));

        let effects = sm.step(Input::OwnershipChanged(true), t(20));

        assert!(
            effects.is_empty(),
            "unknown Active must not wake on gain, got {effects:?}"
        );
    }

    #[test]
    fn ownership_gain_absent_blanked_does_not_wake() {
        let mut sm = sm(500);
        sm.step(Input::ZonePresent(false), t(0));
        drive_blank(&mut sm, t(10), true);
        assert_eq!(sm.phase_name(), "blanked");
        sm.step(Input::OwnershipChanged(false), t(20));

        let effects = sm.step(Input::OwnershipChanged(true), t(30));

        assert!(
            !effects.iter().any(|effect| matches!(
                effect,
                Effect::IssueWake { .. } | Effect::IssueBlank { .. } | Effect::ShowRender { .. }
            )),
            "absent Blanked must not wake or blank on gain, got {effects:?}"
        );
    }

    #[test]
    fn ownership_gain_blanked_zone_unknown_does_not_wake() {
        let mut sm = sm(500);
        drive_blank(&mut sm, t(0), true);
        assert_eq!(sm.phase_name(), "blanked");
        sm.step(Input::OwnershipChanged(false), t(10));

        let effects = sm.step(Input::OwnershipChanged(true), t(20));

        assert!(
            effects.is_empty(),
            "unknown Blanked must not wake on gain, got {effects:?}"
        );
    }

    #[test]
    fn ownership_gain_during_blanking_sets_pending_wake_then_wakes_on_blank_result() {
        let mut sm = sm(500);
        let effects = sm.step(Input::ForceBlank, t(0));
        let blank_gen = match effects.as_slice() {
            [
                Effect::LogTransition { .. },
                Effect::IssueBlank { r#gen, .. },
            ] => *r#gen,
            other => panic!("expected blank effects, got {other:?}"),
        };
        sm.step(Input::OwnershipChanged(false), t(10));
        sm.step(Input::ZonePresent(true), t(20));

        let effects = sm.step(Input::OwnershipChanged(true), t(30));

        assert!(
            sm.pending_wake,
            "ownership gain must defer wake until blank completes"
        );
        assert!(
            !effects
                .iter()
                .any(|effect| matches!(effect, Effect::IssueWake { .. })),
            "in-flight blank must not issue wake immediately, got {effects:?}"
        );

        let effects = sm.step(
            Input::BlankResult {
                r#gen: blank_gen,
                result: Ok(()),
            },
            t(40),
        );

        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::IssueWake { .. })),
            "completed blank must issue the deferred wake, got {effects:?}"
        );
    }

    #[test]
    fn ownership_gain_render_pending_logs_wake_transition() {
        let mut sm = sm_with_ladder(
            500,
            vec![
                render_stage(StageKind::RenderBlack, None),
                controller_stage(BlankMode::PowerOff),
            ],
        );
        sm.step(Input::ZonePresent(false), t(0));
        sm.step(Input::Tick, t(500));
        assert_eq!(sm.phase_name(), "render_pending");
        sm.zone_present = Some(true);
        sm.owned = false;

        let effects = sm.step(Input::OwnershipChanged(true), t(510));

        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                Effect::LogTransition {
                    from: "render_pending",
                    to: "waking",
                    cause: "ownership_acquired",
                }
            )),
            "render-pending ownership gain must log the wake transition, got {effects:?}"
        );
    }

    #[test]
    fn ownership_gain_inhibited_hold_wakes() {
        let mut sm = sm(500);
        sm.step(Input::InhibitorChanged(true), t(0));
        sm.step(Input::OwnershipChanged(false), t(10));

        let effects = sm.step(Input::OwnershipChanged(true), t(20));

        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::IssueWake { .. })),
            "inhibited hold must wake on gain, got {effects:?}"
        );
    }

    #[test]
    fn ownership_gain_paused_hold_wakes() {
        let mut sm = sm(500);
        sm.step(Input::Pause { until: None }, t(0));
        sm.step(Input::OwnershipChanged(false), t(10));

        let effects = sm.step(Input::OwnershipChanged(true), t(20));

        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::IssueWake { .. })),
            "paused hold must wake on gain, got {effects:?}"
        );
    }

    #[test]
    fn ownership_loss_from_blanked_still_yields_active() {
        // regression pin: ownership loss must continue to yield a blanked panel.
        let mut sm = sm(500);
        drive_blank(&mut sm, t(0), true);
        assert_eq!(sm.phase_name(), "blanked");

        sm.step(Input::OwnershipChanged(false), t(10));

        assert_eq!(sm.phase_name(), "active");
    }

    // ── Proptest: liveness & safety ─────────────────────────────────────────

    mod proptest_helpers {
        use super::*;
        use proptest::prelude::*;

        /// Generate an arbitrary `Input` given the current `cmd_gen` for
        /// plausible result generations.
        pub fn arb_input(_cmd_gen: u64) -> impl Strategy<Value = Input> {
            // Wide range so stale and future gens both occur.
            let gen_range = (0u64..=4u64).boxed();

            prop_oneof![
                // ZonePresent
                any::<bool>().prop_map(Input::ZonePresent),
                // Tick
                Just(Input::Tick),
                // InhibitorChanged
                any::<bool>().prop_map(Input::InhibitorChanged),
                // Pause
                (any::<bool>(), any::<u64>()).prop_map(|(has_deadline, offset)| {
                    if has_deadline {
                        Input::Pause {
                            until: Some(Tick(
                                std::time::Instant::now() + Duration::from_millis(offset),
                            )),
                        }
                    } else {
                        Input::Pause { until: None }
                    }
                }),
                // Resume
                Just(Input::Resume),
                // BlankResult with plausible gen
                (gen_range.clone(), any::<bool>()).prop_map(|(r#gen, ok)| {
                    Input::BlankResult {
                        r#gen,
                        result: if ok {
                            Ok(())
                        } else {
                            Err(crate::types::CmdFailure {
                                controller: "prop".into(),
                                error: "simulated".into(),
                            })
                        },
                    }
                }),
                // WakeResult with plausible gen
                (gen_range, any::<bool>()).prop_map(|(r#gen, ok)| {
                    Input::WakeResult {
                        r#gen,
                        result: if ok {
                            Ok(())
                        } else {
                            Err(crate::types::CmdFailure {
                                controller: "prop".into(),
                                error: "simulated".into(),
                            })
                        },
                    }
                }),
                // ForceBlank
                Just(Input::ForceBlank),
                // ForceWake
                Just(Input::ForceWake),
            ]
        }

        /// A recorded issued command for safety analysis.
        pub enum IssuedGen {
            /// A blank was issued.
            Blank,
            /// A wake was issued.
            Wake,
        }

        /// Track effects emitted during a proptest run.
        pub fn track_issued(effects: &[Effect], issued: &mut Vec<IssuedGen>) {
            for e in effects {
                match e {
                    Effect::IssueBlank { .. } => issued.push(IssuedGen::Blank),
                    Effect::IssueWake { .. } => issued.push(IssuedGen::Wake),
                    _ => {}
                }
            }
        }

        /// Drive the state machine to Active using deterministic inputs.
        /// Returns the `now` Tick after recovery.
        pub fn drive_to_recovery(sm: &mut DisplayStateMachine, mut now: Tick) -> Tick {
            // Resolve any in-flight command left over from random steps.
            if matches!(sm.phase(), Phase::Blanking) {
                let r#gen = sm.cmd_gen();
                let _ = sm.step(
                    Input::BlankResult {
                        r#gen,
                        result: Ok(()),
                    },
                    now,
                );
            }
            if matches!(sm.phase(), Phase::Waking) {
                let r#gen = sm.cmd_gen();
                let _ = sm.step(
                    Input::WakeResult {
                        r#gen,
                        result: Ok(()),
                    },
                    now,
                );
            }

            // Feed presence.
            let _ = sm.step(Input::ZonePresent(true), now);

            for _round in 0..20 {
                let effects = sm.step(Input::Tick, now);

                // Process scheduled ticks first.
                let mut schedules: Vec<Tick> = effects
                    .iter()
                    .filter_map(|e| {
                        if let Effect::ScheduleTickAt(tick) = e {
                            Some(*tick)
                        } else {
                            None
                        }
                    })
                    .collect();

                // Process issued commands.
                for e in &effects {
                    match e {
                        Effect::IssueBlank { r#gen, .. } => {
                            let _ = sm.step(
                                Input::BlankResult {
                                    r#gen: *r#gen,
                                    result: Ok(()),
                                },
                                now,
                            );
                        }
                        Effect::IssueWake { r#gen } => {
                            let _ = sm.step(
                                Input::WakeResult {
                                    r#gen: *r#gen,
                                    result: Ok(()),
                                },
                                now,
                            );
                        }
                        _ => {}
                    }
                }

                // Feed scheduled ticks.
                for sched in schedules.drain(..) {
                    now = sched;
                    let sub = sm.step(Input::Tick, sched);
                    // Process any commands issued by the tick.
                    for e in &sub {
                        match e {
                            Effect::IssueBlank { r#gen, .. } => {
                                let _ = sm.step(
                                    Input::BlankResult {
                                        r#gen: *r#gen,
                                        result: Ok(()),
                                    },
                                    sched,
                                );
                            }
                            Effect::IssueWake { r#gen } => {
                                let _ = sm.step(
                                    Input::WakeResult {
                                        r#gen: *r#gen,
                                        result: Ok(()),
                                    },
                                    sched,
                                );
                            }
                            _ => {}
                        }
                    }
                }

                if matches!(sm.phase(), Phase::Active) {
                    break;
                }
                // Advance time slightly for the next round.
                now = Tick(now.0 + Duration::from_millis(1));
            }
            now
        }
    }

    use proptest::prop_assert;
    use proptest::proptest;
    use proptest_helpers::*;

    proptest! {
        #[test]
        fn state_machine_liveness_and_safety(
            steps in proptest::collection::vec(
                (arb_input(0), 1u64..600u64),
                1..200,
            ),
        ) {
            let mut sm = sm(500);
            let mut issued: Vec<IssuedGen> = Vec::new();

            // Replay random steps.
            for (input, offset_ms) in &steps {
                let now = Tick(
                    std::time::Instant::now()
                        .checked_add(Duration::from_millis(*offset_ms))
                        .unwrap(),
                );

                // Step must never panic.
                let effects = sm.step(input.clone(), now);
                track_issued(&effects, &mut issued);

                // Property: every effects batch containing IssueWake MUST also
                // contain ScheduleTickAt (the machine owns its exit driver).
                let has_wake = effects.iter().any(|e| matches!(e, Effect::IssueWake { .. }));
                if has_wake {
                    let has_tick = effects
                        .iter()
                        .any(|e| matches!(e, Effect::ScheduleTickAt(_)));
                    prop_assert!(
                        has_tick,
                        "IssueWake batch missing ScheduleTickAt at step {}",
                        offset_ms
                    );
                }
            }

            // LIVENESS: after feeding presence + driving deterministically,
            // the machine MUST recover to Active.
            let base = std::time::Instant::now()
                .checked_add(Duration::from_secs(1))
                .unwrap();
            let recovery_now = drive_to_recovery(&mut sm, Tick(base));
            prop_assert!(
                matches!(sm.phase(), Phase::Active),
                "machine stuck in {:?} after recovery drive; now={recovery_now:?}",
                sm.phase()
            );
        }

        #[test]
        fn lost_wake_result_recovers_via_ticks(
            steps in proptest::collection::vec(
                (arb_input(0), 1u64..600u64),
                1..200,
            ),
        ) {
            let mut sm = sm(500);

            // Replay random steps.
            for (input, offset_ms) in &steps {
                let now = Tick(
                    std::time::Instant::now()
                        .checked_add(Duration::from_millis(*offset_ms))
                        .unwrap(),
                );
                let _ = sm.step(input.clone(), now);
            }

            // Resolve any in-flight command left over from random steps, so
            // we start the tick-only drive in a clean state.
            if matches!(sm.phase(), Phase::Blanking) {
                let r#gen = sm.cmd_gen();
                let _ = sm.step(
                    Input::BlankResult {
                        r#gen,
                        result: Ok(()),
                    },
                    Tick(std::time::Instant::now()),
                );
            }
            if matches!(sm.phase(), Phase::Waking) {
                let r#gen = sm.cmd_gen();
                let _ = sm.step(
                    Input::WakeResult {
                        r#gen,
                        result: Ok(()),
                    },
                    Tick(std::time::Instant::now()),
                );
            }

            // Feed presence to try to wake.
            let base = std::time::Instant::now()
                .checked_add(Duration::from_secs(1))
                .unwrap();
            let mut now = Tick(base);
            let _ = sm.step(Input::ZonePresent(true), now);

            // Drive only with Ticks at each ScheduleTickAt for up to 10
            // rounds — never deliver WakeResults.  The machine must keep
            // emitting IssueWake (liveness under lost results).
            for _round in 0..10 {
                let effects = sm.step(Input::Tick, now);

                // Collect scheduled ticks.
                let schedules: Vec<Tick> = effects
                    .iter()
                    .filter_map(|e| {
                        if let Effect::ScheduleTickAt(t) = e {
                            Some(*t)
                        } else {
                            None
                        }
                    })
                    .collect();

                // If the machine is Waking, ticks MUST produce IssueWake.
                if matches!(sm.phase(), Phase::Waking) {
                    let has_wake = effects.iter().any(|e| matches!(e, Effect::IssueWake { .. }));
                    prop_assert!(
                        has_wake,
                        "Waking + Tick must emit IssueWake (lost-result liveness)"
                    );
                }

                if schedules.is_empty() {
                    break;
                }
                now = schedules[0];
            }

            // Now deliver ONE WakeResult with the current gen → must reach Active.
            if matches!(sm.phase(), Phase::Waking) {
                let r#gen = sm.cmd_gen();
                let _ = sm.step(
                    Input::WakeResult {
                        r#gen,
                        result: Ok(()),
                    },
                    now,
                );
            }
            prop_assert!(
                matches!(sm.phase(), Phase::Active),
                "machine stuck in {:?} after WakeResult Ok",
                sm.phase()
            );
        }
    }
}
// ── Ladder tests ─────────────────────────────────────────────────────────────

#[cfg(test)]
#[allow(unused_must_use, dead_code)]
mod ladder_tests {
    use super::*;

    // ── Helpers ───────────────────────────────────────────────────────────

    fn off_stage() -> LadderStage {
        LadderStage {
            kind: StageKind::Controller(BlankMode::PowerOff),
            dwell: None,
        }
    }

    fn render_black_stage(dwell_secs: u64) -> LadderStage {
        LadderStage {
            kind: StageKind::RenderBlack,
            dwell: Some(Duration::from_secs(dwell_secs)),
        }
    }

    fn controller_stage(mode: BlankMode, dwell: Option<Duration>) -> LadderStage {
        LadderStage {
            kind: StageKind::Controller(mode),
            dwell,
        }
    }

    fn cmd_failure(ctrl: &str) -> crate::types::CmdFailure {
        crate::types::CmdFailure {
            controller: ctrl.into(),
            error: "test failure".into(),
        }
    }

    fn t(offset_ms: u64) -> Tick {
        Tick(
            std::time::Instant::now()
                .checked_add(Duration::from_millis(offset_ms))
                .unwrap(),
        )
    }

    fn timings(grace_ms: u64) -> SmTimings {
        SmTimings {
            grace_period: Duration::from_millis(grace_ms),
            min_blank_time: Duration::from_secs(10),
            min_wake_time: Duration::from_secs(0),
            startup_holdoff: Duration::from_secs(0),
            wake_retry_interval: Duration::from_millis(100),
        }
    }

    fn sm_with(ladder: Vec<LadderStage>) -> DisplayStateMachine {
        DisplayStateMachine::new(timings(500), ladder, t(0))
    }

    /// Return the scheduled stage tick from `ScheduleStageTickAt`, if present.
    fn get_schedule_stage_tick(effects: &[Effect]) -> Option<Tick> {
        effects.iter().find_map(|e| {
            if let Effect::ScheduleStageTickAt { at, .. } = e {
                Some(*at)
            } else {
                None
            }
        })
    }

    /// Drive through Grace expiry and enter the first ladder stage.
    fn drive_to_entry(sm: &mut DisplayStateMachine) -> Vec<Effect> {
        let t0 = t(0);
        sm.step(Input::ZonePresent(false), t0);
        let grace_tick = t(550);
        sm.step(Input::Tick, grace_tick)
    }

    /// Drive to `RenderPending` for a render stage, then confirm `RenderResult`
    /// `Ok`, ending in `Staged`.  Returns the stage generation.
    #[allow(clippy::needless_pass_by_value)]
    fn drive_to_staged(sm: &mut DisplayStateMachine) -> u64 {
        let effects = drive_to_entry(sm);
        let r#gen = effects
            .iter()
            .find_map(|e| {
                if let Effect::ShowRender { r#gen, .. } = e {
                    Some(*r#gen)
                } else {
                    None
                }
            })
            .expect("expected ShowRender effect");
        sm.step(
            Input::RenderResult {
                r#gen,
                result: Ok(()),
            },
            t(600),
        );
        r#gen
    }

    /// Feed a `BlankResult` `Ok` to complete a controller-stage blank.
    fn feed_blank_ok(sm: &mut DisplayStateMachine) {
        let r#gen = sm.cmd_gen();
        sm.step(
            Input::BlankResult {
                r#gen,
                result: Ok(()),
            },
            t(700),
        );
    }

    // ── Tests ─────────────────────────────────────────────────────────────

    #[test]
    fn inhibitor_blocks_ladder_advance_after_controller_blank() {
        let mut sm = sm_with(vec![
            controller_stage(BlankMode::PowerOff, Some(Duration::from_secs(1))),
            off_stage(),
        ]);
        drive_to_entry(&mut sm);
        feed_blank_ok(&mut sm);
        assert_eq!(sm.phase(), &Phase::Blanked);

        sm.step(Input::InhibitorChanged(true), t(900));
        let effects = sm.step(
            Input::StageTick {
                r#gen: sm.stage_gen,
            },
            t(1_800),
        );
        assert!(effects.is_empty(), "an inhibitor must block the next rung");
        assert_eq!(sm.phase(), &Phase::Blanked);
    }

    #[test]
    fn staged_dwell_does_not_advance_without_ownership() {
        let mut sm = sm_with(vec![render_black_stage(1), off_stage()]);
        sm.step(Input::OwnershipChanged(false), t(0));
        sm.step(Input::SoftBlank, t(100));
        let effects = sm.step(
            Input::RenderResult {
                r#gen: sm.stage_gen,
                result: Ok(()),
            },
            t(200),
        );
        let at = get_schedule_stage_tick(&effects).expect("render completion must schedule dwell");
        assert!(matches!(sm.phase(), Phase::Staged { idx: 0, .. }));

        let effects = sm.step(
            Input::StageTick {
                r#gen: sm.stage_gen,
            },
            at,
        );
        assert!(effects.is_empty(), "an unowned ladder must not advance");
        assert!(matches!(sm.phase(), Phase::Staged { idx: 0, .. }));
    }

    #[test]
    fn grace_remains_frozen_until_both_overlays_clear() {
        let now = Tick::now();
        let grace = Duration::from_millis(500);
        let mut sm = sm_with(vec![off_stage()]);
        sm.step(Input::InhibitorChanged(true), now);
        sm.step(Input::Pause { until: None }, now);
        sm.step(Input::ZonePresent(false), now);
        assert_eq!(
            sm.phase(),
            &Phase::Grace {
                until: Tick(now.0 + grace)
            },
            "pre-frozen grace must retain the original deadline in its phase"
        );

        let resume = Tick(now.0 + grace);
        let effects = sm.step(Input::Resume, resume);
        assert!(
            effects.is_empty(),
            "pause removal must not override an inhibitor"
        );
        let effects = sm.step(Input::InhibitorChanged(false), resume);
        assert!(
            matches!(effects.as_slice(), [Effect::ScheduleTickAt(at)] if at.0 == resume.0 + grace)
        );
    }

    #[test]
    fn ladder_entry_reports_transition_and_current_stage() {
        let now = Tick::now();
        let mut sm = sm_with(vec![render_black_stage(1), off_stage()]);
        let (_, transition) = sm.step_with_transition(Input::ZonePresent(true), now);
        assert!(
            transition.is_none(),
            "unchanged phases must not generate a transition"
        );

        let (_, transition) = sm.step_with_transition(Input::SoftBlank, now);
        assert!(
            matches!(
                transition,
                Some((Phase::Active, Phase::RenderPending { idx: 0, .. }))
            ),
            "entering the ladder must report the new phase"
        );
        assert_eq!(sm.current_stage(), None);
        sm.step(
            Input::RenderResult {
                r#gen: sm.stage_gen,
                result: Ok(()),
            },
            now,
        );
        assert_eq!(
            sm.current_stage(),
            Some((0, StageKind::RenderBlack)),
            "display status must include the current ladder rung"
        );
    }

    #[test]
    fn presence_and_input_wake_schedule_retry_after_the_interval() {
        let now = Tick::now();
        for input in [Input::ZonePresent(true), Input::InputWake] {
            let mut sm = sm_with(vec![off_stage()]);
            drive_to_entry(&mut sm);
            feed_blank_ok(&mut sm);
            assert_eq!(sm.phase(), &Phase::Blanked);

            let wake_at = Tick(now.0 + Duration::from_secs(1));
            let effects = sm.step(input, wake_at);
            assert!(
                matches!(effects.as_slice(), [.., Effect::IssueWake { .. }, Effect::ScheduleTickAt(at)] if at.0 == wake_at.0 + sm.timings.wake_retry_interval),
                "wake must issue immediately and schedule its retry after the configured interval"
            );
        }
    }

    #[test]
    fn wake_from_staged_emits_teardown_not_issue_wake() {
        let mut sm = sm_with(vec![render_black_stage(30), off_stage()]);
        drive_to_staged(&mut sm);
        assert_eq!(sm.phase_name(), "staged");

        let effects = sm.step(Input::ZonePresent(true), t(800));
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::TeardownRender { .. })),
            "expected TeardownRender"
        );
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::IssueWake { .. })),
            "must not emit IssueWake from render stage"
        );
        assert_eq!(sm.phase_name(), "active");
    }

    #[test]
    fn force_wake_from_staged_emits_teardown() {
        let mut sm = sm_with(vec![render_black_stage(30), off_stage()]);
        drive_to_staged(&mut sm);

        let effects = sm.step(Input::ForceWake, t(800));
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::TeardownRender { .. })),
            "ForceWake from Staged must emit TeardownRender, got {effects:?}"
        );
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::IssueWake { .. }))
        );
        // Machine may re-enter Grace via deferred_zone_clear since zone was
        // absent, but it MUST NOT stay in a render phase.
        assert!(!matches!(
            sm.phase(),
            Phase::RenderPending { .. } | Phase::Staged { .. }
        ));
        // zone_present=Some(false) after drive_to_staged, so enter_active
        // chains into Grace.  Pin the exact outcome.
        assert_eq!(sm.phase_name(), "grace");
    }

    #[test]
    fn input_wake_from_staged_emits_teardown() {
        let mut sm = sm_with(vec![render_black_stage(30), off_stage()]);
        drive_to_staged(&mut sm);

        let effects = sm.step(Input::InputWake, t(800));
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::TeardownRender { .. })),
            "InputWake from Staged must emit TeardownRender, got {effects:?}"
        );
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::IssueWake { .. }))
        );
        assert!(!matches!(
            sm.phase(),
            Phase::RenderPending { .. } | Phase::Staged { .. }
        ));
        assert_eq!(sm.phase_name(), "grace");
    }

    #[test]
    fn stale_stage_tick_is_dropped() {
        let mut sm = sm_with(vec![render_black_stage(30), off_stage()]);
        let r#gen = drive_to_staged(&mut sm);

        sm.step(Input::ZonePresent(true), t(900));
        assert_eq!(sm.phase_name(), "active");

        sm.step(Input::ZonePresent(false), t(1000));
        let grace_tick = t(1550);
        sm.step(Input::Tick, grace_tick);
        assert_eq!(sm.phase_name(), "render_pending");

        let effects = sm.step(Input::StageTick { r#gen }, t(1600));
        assert!(
            effects.is_empty(),
            "stale stage-tick must produce empty effects, got {effects:?}"
        );
    }

    #[test]
    fn stale_render_result_is_dropped() {
        let mut sm = sm_with(vec![render_black_stage(30), off_stage()]);
        let effects = drive_to_entry(&mut sm);
        let r#gen = effects
            .iter()
            .find_map(|e| {
                if let Effect::ShowRender { r#gen, .. } = e {
                    Some(*r#gen)
                } else {
                    None
                }
            })
            .expect("expected ShowRender");
        assert_eq!(sm.phase_name(), "render_pending");

        // Feed a gen-MISMATCHED RenderResult while still in RenderPending.
        // This tests the RenderPending arm's gen-mismatch branch, NOT the
        // Active-stage stale-drop arm.
        let effects = sm.step(
            Input::RenderResult {
                r#gen: r#gen + 1, // mismatched — doesn't match pending_gen
                result: Ok(()),
            },
            t(700),
        );
        assert!(
            effects.is_empty(),
            "stale RenderResult must be dropped, got {effects:?}"
        );
        // Machine must still be in RenderPending — not advanced.
        assert_eq!(sm.phase_name(), "render_pending");
    }

    #[test]
    fn render_fail_waits_before_next_render_stage() {
        let mut sm = sm_with(vec![
            LadderStage {
                kind: StageKind::RenderScreensaver,
                dwell: Some(Duration::from_secs(60)),
            },
            LadderStage {
                kind: StageKind::RenderBlack,
                dwell: Some(Duration::from_secs(60)),
            },
            off_stage(),
        ]);

        let effects = drive_to_entry(&mut sm);
        let r#gen = effects
            .iter()
            .find_map(|e| {
                if let Effect::ShowRender { r#gen, .. } = e {
                    Some(*r#gen)
                } else {
                    None
                }
            })
            .expect("expected ShowRender for idx:0");

        let fx = sm.step(
            Input::RenderResult {
                r#gen,
                result: Err(cmd_failure("render-screensaver")),
            },
            t(700),
        );
        assert!(!fx.iter().any(|e| matches!(e, Effect::IssueBlank { .. })));
        assert!(
            !fx.iter().any(|e| matches!(e, Effect::ShowRender { .. })),
            "must not emit ShowRender for idx:1"
        );
        assert!(matches!(sm.phase(), Phase::Staged { idx: 0, .. }));
        let at = get_schedule_stage_tick(&fx).expect("failed render must schedule its dwell");
        let fx = sm.step(
            Input::StageTick {
                r#gen: sm.stage_gen,
            },
            at,
        );
        assert!(
            fx.iter()
                .any(|e| matches!(e, Effect::ShowRender { idx: 1, .. }))
        );
    }

    #[test]
    fn render_only_failure_keeps_nonterminal_dwell() {
        let mut sm = sm_with(vec![
            LadderStage {
                kind: StageKind::RenderScreensaver,
                dwell: Some(Duration::from_secs(60)),
            },
            LadderStage {
                kind: StageKind::RenderBlack,
                dwell: Some(Duration::from_secs(60)),
            },
        ]);

        let effects = drive_to_entry(&mut sm);
        let r#gen = effects
            .iter()
            .find_map(|e| {
                if let Effect::ShowRender { r#gen, .. } = e {
                    Some(*r#gen)
                } else {
                    None
                }
            })
            .expect("expected ShowRender for idx:0");

        let fx = sm.step(
            Input::RenderResult {
                r#gen,
                result: Err(cmd_failure("render-screensaver")),
            },
            t(700),
        );
        assert!(
            !fx.iter()
                .any(|e| matches!(e, Effect::TeardownRender { .. }))
        );
        assert!(
            !fx.iter().any(|e| matches!(e, Effect::ShowRender { .. })),
            "render failure must wait before the next render stage"
        );
        assert!(matches!(sm.phase(), Phase::Staged { idx: 0, .. }));
        assert!(get_schedule_stage_tick(&fx).is_some());
    }

    #[test]
    fn render_failure_keeps_ladder_timing_before_power_off() {
        let mut sm = sm_with(vec![
            LadderStage {
                kind: StageKind::RenderScreensaver,
                dwell: Some(Duration::from_secs(300)),
            },
            render_black_stage(600),
            off_stage(),
        ]);
        let entry = drive_to_entry(&mut sm);
        assert!(
            entry
                .iter()
                .any(|e| matches!(e, Effect::ShowRender { idx: 0, .. }))
        );
        assert!(!entry.iter().any(|e| matches!(e, Effect::IssueBlank { .. })));
        let start = t(600);
        let fx = sm.step(
            Input::RenderResult {
                r#gen: sm.stage_gen,
                result: Err(cmd_failure("render-screensaver")),
            },
            start,
        );
        assert!(
            !fx.iter().any(|e| matches!(e, Effect::IssueBlank { .. })),
            "render failure must not blank before the dwell"
        );
        assert!(matches!(sm.phase(), Phase::Staged { idx: 0, .. }));
        assert!(fx.iter().any(|e| matches!(
            e,
            Effect::LogTransition {
                from: "render_pending",
                to: "staged",
                cause: "render_failed"
            }
        )));
        let black_at = Tick(start.0 + Duration::from_secs(300));
        assert_eq!(
            get_schedule_stage_tick(&fx),
            Some(black_at),
            "failed render must schedule the five-minute dwell"
        );
        let fx = sm.step(
            Input::StageTick {
                r#gen: sm.stage_gen,
            },
            black_at,
        );
        assert!(fx.iter().any(|e| matches!(
            e,
            Effect::ShowRender {
                idx: 1,
                kind: StageKind::RenderBlack,
                ..
            }
        )));
        assert!(!fx.iter().any(|e| matches!(e, Effect::IssueBlank { .. })));
        let fx = sm.step(
            Input::RenderResult {
                r#gen: sm.stage_gen,
                result: Err(cmd_failure("render-black")),
            },
            black_at,
        );
        assert!(matches!(sm.phase(), Phase::Staged { idx: 1, .. }));
        assert!(!fx.iter().any(|e| matches!(e, Effect::IssueBlank { .. })));
        let off_at = Tick(start.0 + Duration::from_secs(900));
        assert_eq!(get_schedule_stage_tick(&fx), Some(off_at));
        let fx = sm.step(
            Input::StageTick {
                r#gen: sm.stage_gen,
            },
            off_at,
        );
        assert!(fx.iter().any(|e| matches!(
            e,
            Effect::IssueBlank {
                mode: BlankMode::PowerOff,
                ..
            }
        )));
    }

    #[test]
    fn presence_after_render_failure_wakes_without_blank() {
        let mut sm = sm_with(vec![render_black_stage(300), off_stage()]);
        let entry = drive_to_entry(&mut sm);
        let failed = sm.step(
            Input::RenderResult {
                r#gen: sm.stage_gen,
                result: Err(cmd_failure("render-black")),
            },
            t(600),
        );
        let present = sm.step(Input::ZonePresent(true), t(700));
        assert!(
            entry
                .iter()
                .chain(&failed)
                .chain(&present)
                .all(|e| !matches!(e, Effect::IssueBlank { .. })),
            "presence after render failure must never issue a blank"
        );
        assert!(matches!(sm.phase(), Phase::Active));
        assert!(
            present
                .iter()
                .any(|e| matches!(e, Effect::TeardownRender { .. }))
        );
    }

    #[test]
    fn render_failure_on_terminal_render_stage_returns_active() {
        let mut sm = sm_with(vec![
            LadderStage {
                kind: StageKind::RenderScreensaver,
                dwell: Some(Duration::from_secs(300)),
            },
            LadderStage {
                kind: StageKind::RenderBlack,
                dwell: None,
            },
        ]);
        sm.step(Input::SoftBlank, t(0));
        let fx = sm.step(
            Input::RenderResult {
                r#gen: sm.stage_gen,
                result: Ok(()),
            },
            t(10),
        );
        let at = get_schedule_stage_tick(&fx).expect("screensaver dwell");
        let fx = sm.step(
            Input::StageTick {
                r#gen: sm.stage_gen,
            },
            at,
        );
        assert!(
            fx.iter()
                .any(|e| matches!(e, Effect::ShowRender { idx: 1, .. }))
        );
        let fx = sm.step(
            Input::RenderResult {
                r#gen: sm.stage_gen,
                result: Err(cmd_failure("render-black")),
            },
            at,
        );
        assert!(
            fx.iter()
                .any(|e| matches!(e, Effect::TeardownRender { .. }))
        );
        assert!(matches!(sm.phase(), Phase::Active));
        assert!(!fx.iter().any(|e| matches!(
            e,
            Effect::IssueBlank { .. } | Effect::ScheduleStageTickAt { .. }
        )));
    }

    #[test]
    fn single_off_stage_reproduces_m1_blank_path() {
        let mut sm = sm_with(vec![off_stage()]);
        let effects = drive_to_entry(&mut sm);
        assert!(
            effects.iter().any(|e| matches!(
                e,
                Effect::IssueBlank {
                    mode: BlankMode::PowerOff,
                    ..
                }
            )),
            "expected IssueBlank(PowerOff) for single off stage"
        );
        feed_blank_ok(&mut sm);
        assert_eq!(sm.phase_name(), "blanked");
    }

    #[test]
    fn controller_stage_dwell_advance() {
        let mut sm = sm_with(vec![
            LadderStage {
                kind: StageKind::Controller(BlankMode::BrightnessZero),
                dwell: Some(Duration::from_secs(300)),
            },
            off_stage(),
        ]);

        let effects = drive_to_entry(&mut sm);
        assert!(
            effects.iter().any(|e| matches!(
                e,
                Effect::IssueBlank {
                    mode: BlankMode::BrightnessZero,
                    ..
                }
            )),
            "expected IssueBlank(BrightnessZero), got {effects:?}"
        );
        feed_blank_ok(&mut sm);
        assert_eq!(sm.phase_name(), "blanked");

        let r#gen = sm.stage_gen;
        assert!(r#gen > 0, "stage_gen must have been bumped");

        let fx = sm.step(Input::StageTick { r#gen }, t(1000));
        assert!(
            fx.iter().any(|e| matches!(
                e,
                Effect::IssueBlank {
                    mode: BlankMode::PowerOff,
                    ..
                }
            )),
            "expected advance to IssueBlank(PowerOff), got {fx:?}"
        );
    }

    #[test]
    fn stage_tick_render_to_controller_emits_teardown_before_blank() {
        // Per R7 + the live-observed P1 acceptance gap: when a stage dwell
        // ticks out of a render stage into a controller stage, the orphaned
        // wl_surface must be torn down BEFORE the controller blank fires.
        // Without the TeardownRender, the controller blanks the panel but
        // the overlay stays mapped on top — panel re-lit with the
        // black-stuck overlay covering it.
        let mut sm = sm_with(vec![render_black_stage(30), off_stage()]);

        let _show_gen = drive_to_staged(&mut sm);
        assert_eq!(sm.phase_name(), "staged");
        // drive_to_staged bumps stage_gen twice (enter_ladder_stage + the
        // schedule_stage_tick that follows RenderResult Ok).  The
        // Staged-phase gen is the SECOND bump — capture it here, the
        // _show_gen captured above is the prior gen.
        let staged_gen = sm.stage_gen;

        let fx = sm.step(Input::StageTick { r#gen: staged_gen }, t(2000));

        // Both effects must be present.
        let teardown_pos = fx
            .iter()
            .position(|e| matches!(e, Effect::TeardownRender { .. }))
            .unwrap_or_else(|| panic!("expected TeardownRender, got {fx:?}"));
        let blank_pos = fx
            .iter()
            .position(|e| {
                matches!(
                    e,
                    Effect::IssueBlank {
                        mode: BlankMode::PowerOff,
                        ..
                    }
                )
            })
            .unwrap_or_else(|| panic!("expected IssueBlank(PowerOff), got {fx:?}"));

        // TeardownRender must be ordered BEFORE the IssueBlank — the
        // controller blank can only fire after the overlay surface is gone.
        assert!(
            teardown_pos < blank_pos,
            "TeardownRender (pos {teardown_pos}) must be ordered BEFORE IssueBlank (pos {blank_pos}), got {fx:?}"
        );

        // The TeardownRender must use the OLD render stage's gen — captured
        // by enter_ladder_stage BEFORE the bump at the start of stage
        // entry.  This matches the convention used by `teardown_render`
        // and ForceBlank from Staged / RenderPending (see lines 964,
        // 1062, 1354): the teardown always carries the current stage_gen
        // so the backend can match it against the live surface.
        let teardown_gen = match &fx[teardown_pos] {
            Effect::TeardownRender { r#gen } => *r#gen,
            _ => unreachable!(),
        };
        assert_eq!(
            teardown_gen, staged_gen,
            "TeardownRender must use the OLD stage_gen ({staged_gen}) captured before the bump, got {teardown_gen}"
        );

        assert_eq!(sm.phase_name(), "blanking");
    }

    #[test]
    fn stage_tick_render_to_render_advance_does_not_emit_teardown() {
        // The backend reuses the same wl_surface for back-to-back render
        // stages (e.g. RenderBlack → RenderScreensaver dwell escalation).
        // Tearing down between render→render would force an unnecessary
        // configure/commit cycle.  Only render→controller must tear down.
        let mut sm = sm_with(vec![
            render_black_stage(30),
            LadderStage {
                kind: StageKind::RenderScreensaver,
                dwell: Some(Duration::from_secs(30)),
            },
        ]);

        let _show_gen = drive_to_staged(&mut sm);
        assert_eq!(sm.phase_name(), "staged");
        let staged_gen = sm.stage_gen;

        let fx = sm.step(Input::StageTick { r#gen: staged_gen }, t(2000));

        assert!(
            !fx.iter()
                .any(|e| matches!(e, Effect::TeardownRender { .. })),
            "render→render advance must NOT emit TeardownRender, got {fx:?}"
        );
        assert!(
            fx.iter().any(|e| matches!(e, Effect::ShowRender { .. })),
            "expected ShowRender for the next render stage, got {fx:?}"
        );
        assert_eq!(sm.phase_name(), "render_pending");
    }

    #[test]
    fn inhibitor_freezes_stage_advance_wake_unaffected() {
        let mut sm = sm_with(vec![render_black_stage(30), off_stage()]);
        // drive_to_staged bumps stage_gen to 2 (enter_ladder_stage→1,
        // RenderResult(Ok)→schedule_stage_tick→2).  Capture the post-bump
        // gen so the StageTick gen-matches and the freeze is the only
        // reason it gets dropped.
        let _ = drive_to_staged(&mut sm);
        let gen_now = sm.stage_gen; // 2

        // Use Pause to freeze the dwell timer — it sets
        // stage_dwell_frozen_remaining but does NOT set overlays.inhibited,
        // so stage_advance_frozen() becomes the SOLE gate dropping StageTick.
        sm.step(Input::Pause { until: None }, t(700));
        assert!(sm.stage_advance_frozen(), "Pause must set the freeze flag");

        let fx = sm.step(Input::StageTick { r#gen: gen_now }, t(800));
        assert!(
            fx.iter().all(|e| !matches!(e, Effect::IssueBlank { .. })),
            "frozen stage must not advance, got {fx:?}"
        );

        // Wake still works during pause (pause doesn't gate wake).
        let fx = sm.step(Input::ZonePresent(true), t(900));
        assert!(
            fx.iter()
                .any(|e| matches!(e, Effect::TeardownRender { .. })),
            "wake must work during pause"
        );
        assert_eq!(sm.phase_name(), "active");
    }

    #[test]
    fn resume_rearms_stage_tick() {
        let mut sm = sm_with(vec![render_black_stage(30), off_stage()]);
        drive_to_staged(&mut sm);

        sm.step(Input::InhibitorChanged(true), t(700));
        assert!(sm.stage_advance_frozen());

        sm.step(Input::InhibitorChanged(false), t(800));
        assert!(!sm.stage_advance_frozen());
    }

    /// Regression test for issue #203: the inhibitor freeze site must capture
    /// the remaining dwell at freeze time, not set it to zero.
    ///
    /// Bug: inhibitor freeze sets `stage_dwell_frozen_remaining = Some(Duration::ZERO)`.
    /// Fix: capture `deadline.saturating_duration_since(now)` at freeze time.
    #[test]
    fn freeze_inhibitor_preserves_remaining_dwell() {
        let mut sm = sm_with(vec![render_black_stage(60), off_stage()]);
        drive_to_staged(&mut sm);

        let freeze_tick = t(0);
        let unfreeze_tick = t(10);

        sm.step(Input::InhibitorChanged(true), freeze_tick);
        assert!(
            sm.stage_dwell_frozen_remaining.is_some(),
            "freeze must set stage_dwell_frozen_remaining"
        );

        // With the bug: frozen_remaining = Some(Duration::ZERO).
        // With the fix: frozen_remaining ≈ 60s.
        let frozen_remaining = sm.stage_dwell_frozen_remaining;
        assert!(
            frozen_remaining.is_some_and(|r| r > Duration::from_secs(50)),
            "frozen remaining must be > 50s (not 0), got {frozen_remaining:?} — \
             BUG: freeze site captured remaining=0"
        );

        let fx = sm.step(Input::InhibitorChanged(false), unfreeze_tick);
        assert!(!sm.stage_advance_frozen());

        let rearm_tick =
            get_schedule_stage_tick(&fx).expect("unfreeze must emit ScheduleStageTickAt");
        let rearm_vs_unfreeze = rearm_tick.0.saturating_duration_since(unfreeze_tick.0);
        assert!(
            rearm_vs_unfreeze > Duration::from_secs(50),
            "rearm must not fire immediately: rearm_vs_unfreeze={rearm_vs_unfreeze:?}, \
             expected >50s — BUG: rearmed immediately"
        );
    }

    /// Regression test for issue #203: the pause freeze site must also capture
    /// the remaining dwell at freeze time.
    #[test]
    fn freeze_pause_preserves_remaining_dwell() {
        let mut sm = sm_with(vec![render_black_stage(60), off_stage()]);
        drive_to_staged(&mut sm);

        let pause_tick = t(0);
        let resume_tick = t(10);

        sm.step(Input::Pause { until: None }, pause_tick);
        assert!(
            sm.stage_dwell_frozen_remaining.is_some(),
            "pause must set stage_dwell_frozen_remaining"
        );

        let frozen_remaining = sm.stage_dwell_frozen_remaining;
        assert!(
            frozen_remaining.is_some_and(|r| r > Duration::from_secs(50)),
            "frozen remaining must be > 50s (not 0), got {frozen_remaining:?} — \
             BUG: freeze site captured remaining=0"
        );

        let fx = sm.step(Input::Resume, resume_tick);
        assert!(!sm.stage_advance_frozen());

        let rearm_tick =
            get_schedule_stage_tick(&fx).expect("resume must emit ScheduleStageTickAt");
        let rearm_vs_resume = rearm_tick.0.saturating_duration_since(resume_tick.0);
        assert!(
            rearm_vs_resume > Duration::from_secs(50),
            "rearm must not fire immediately: rearm_vs_resume={rearm_vs_resume:?}, \
             expected >50s — BUG: rearmed immediately"
        );
    }

    #[test]
    fn wake_from_every_stage_correct() {
        let ladder = vec![
            LadderStage {
                kind: StageKind::RenderBlack,
                dwell: Some(Duration::from_secs(60)),
            },
            controller_stage(BlankMode::BrightnessZero, Some(Duration::from_secs(300))),
            off_stage(),
        ];

        let mut sm = sm_with(ladder.clone());
        sm.step(Input::ZonePresent(false), t(0));
        assert_eq!(sm.phase_name(), "grace");
        let fx = sm.step(Input::ZonePresent(true), t(100));
        assert_eq!(sm.phase_name(), "active");
        assert!(
            fx.iter().any(|e| matches!(
                e,
                Effect::LogTransition {
                    cause: "presence_during_grace",
                    ..
                }
            )),
            "wake-from-Grace lost"
        );

        let mut sm = sm_with(ladder.clone());
        let _ = drive_to_entry(&mut sm);
        assert_eq!(sm.phase_name(), "render_pending");
        let fx = sm.step(Input::ZonePresent(true), t(600));
        assert_eq!(sm.phase_name(), "active");
        assert!(
            fx.iter()
                .any(|e| matches!(e, Effect::TeardownRender { .. })),
            "wake from RenderPending must emit TeardownRender"
        );

        let mut sm = sm_with(ladder.clone());
        drive_to_staged(&mut sm);
        let fx = sm.step(Input::ZonePresent(true), t(800));
        assert_eq!(sm.phase_name(), "active");
        assert!(
            fx.iter()
                .any(|e| matches!(e, Effect::TeardownRender { .. })),
            "wake from Staged must emit TeardownRender"
        );

        // Wake from Blanked (terminal) — emits IssueWake.
        let mut sm = sm_with(vec![off_stage()]);
        let _ = drive_to_entry(&mut sm);
        feed_blank_ok(&mut sm);
        assert_eq!(sm.phase_name(), "blanked");
        let fx = sm.step(Input::ZonePresent(true), t(900));
        assert!(
            fx.iter().any(|e| matches!(e, Effect::IssueWake { .. })),
            "wake from Blanked (terminal) must emit IssueWake"
        );

        // Wake from Blanked (NON-terminal) — a controller stage WITH dwell.
        // The stage-tick was scheduled, but ZonePresent must still wake via
        // IssueWake (controller path), NOT TeardownRender (render path).
        let mut sm = sm_with(vec![
            controller_stage(BlankMode::PowerOff, Some(Duration::from_secs(300))),
            off_stage(),
        ]);
        let _ = drive_to_entry(&mut sm);
        feed_blank_ok(&mut sm);
        // Stage-tick should have been scheduled (non-terminal).
        assert!(sm.stage_gen > 0, "stage_gen must be bumped");
        assert_eq!(sm.phase_name(), "blanked");
        // Wake.
        let fx = sm.step(Input::ZonePresent(true), t(950));
        assert!(
            fx.iter().any(|e| matches!(e, Effect::IssueWake { .. })),
            "wake from Blanked (non-terminal) must emit IssueWake, got {fx:?}"
        );
        assert!(
            !fx.iter()
                .any(|e| matches!(e, Effect::TeardownRender { .. })),
            "wake from Blanked must NOT emit TeardownRender (controller path)"
        );
    }

    #[test]
    fn ownership_loss_from_active_no_entry() {
        let mut sm = sm_with(vec![render_black_stage(30), off_stage()]);
        sm.step(Input::OwnershipChanged(false), t(0));
        sm.step(Input::ZonePresent(false), t(10));
        let grace_tick = t(550);
        let fx = sm.step(Input::Tick, grace_tick);
        assert!(
            !fx.iter()
                .any(|e| matches!(e, Effect::IssueBlank { .. } | Effect::ShowRender { .. })),
            "Grace expiry must not enter blank stage when unowned"
        );
        assert_eq!(sm.phase_name(), "grace");
    }

    #[test]
    fn ownership_loss_from_staged_yields() {
        let mut sm = sm_with(vec![render_black_stage(30), off_stage()]);
        drive_to_staged(&mut sm);
        assert_eq!(sm.phase_name(), "staged");

        let fx = sm.step(Input::OwnershipChanged(false), t(700));
        assert!(
            fx.iter()
                .any(|e| matches!(e, Effect::TeardownRender { .. })),
            "ownership loss from Staged must teardown, got {fx:?}"
        );
        assert!(!matches!(
            sm.phase(),
            Phase::RenderPending { .. } | Phase::Staged { .. }
        ));
    }

    #[test]
    fn phase_name_returns_render_pending_and_staged() {
        let mut sm = sm_with(vec![render_black_stage(30), off_stage()]);
        let _ = drive_to_entry(&mut sm);
        assert_eq!(sm.phase_name(), "render_pending");

        let mut sm = sm_with(vec![render_black_stage(30), off_stage()]);
        drive_to_staged(&mut sm);
        assert_eq!(sm.phase_name(), "staged");
    }
}
