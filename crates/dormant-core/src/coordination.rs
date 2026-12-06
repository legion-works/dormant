//! Daemon-lifetime ownership verdicts for displays shared across instances.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, Instant};

use crate::ownership::OwnershipGate;
use crate::traits::PanelState;
use crate::types::DisplayId;

/// Interval used to rate-limit logs while shared-display input polling fails.
pub const COORD_POLL_FAILING_LOG_INTERVAL: Duration = Duration::from_secs(30);

/// Per-display transition rate limit for a shared panel's ownership verdict.
///
/// The poller supplies this policy together with an explicit clock value so the
/// coordination cache remains deterministic under tests and paused runtime time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnershipFlapPolicy {
    /// Maximum committed transitions allowed during [`Self::window`].
    pub threshold: u32,
    /// Sliding interval used to count committed ownership transitions.
    pub window: Duration,
    /// Quiet interval required before a contested display resumes evaluation.
    pub settle: Duration,
}

/// One successful VCP `0x60` read with its configured aliases and sampled
/// panel state.
#[derive(Debug, Clone)]
pub struct InputObservation<'a> {
    /// Hold a new ownership gain until the rules engine handles soft blanking.
    pub refuse_gain: bool,
    /// Raw input-source code read from the panel.
    pub observed: u8,
    /// Configured aliases used to classify [`Self::observed`].
    pub aliases: &'a InputCodeAliases,
    /// Panel state sampled alongside the input-source read.
    pub panel_state: Option<PanelState>,
}

impl OwnershipFlapPolicy {
    const fn disabled() -> Self {
        Self {
            threshold: u32::MAX,
            window: Duration::MAX,
            settle: Duration::MAX,
        }
    }
}

/// Mapping of local and peer input-source codes used to classify a raw VCP 0x60
/// reading. The local write code can alias a different read-back value (e.g. the
/// operator's AOC panel is written with `0x15` but reads back `0x10`); both
/// classify as [`InputSourceObservation::Local`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputCodeAliases {
    /// The VCP 0x60 code that the panel reports when this instance's input is
    /// selected.
    pub local_read: u8,
    /// The VCP 0x60 write code used to select this instance's input (may differ
    /// from `local_read` on panels that alias the write register).
    pub local_write: u8,
    /// The VCP 0x60 code reported when the configured peer's input is selected.
    pub peer_read: Option<u8>,
    /// The VCP 0x60 write code for the peer input. `None` when unknown.
    pub peer_write: Option<u8>,
}

/// Classification of a raw VCP 0x60 input-source value against the configured
/// local and peer aliases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputSourceObservation {
    /// The input is currently the local machine's source.
    Local,
    /// The input is currently a configured peer's source.
    Peer,
    /// An unrecognised code — repeatedly identical unknowns may confirm a loss;
    /// differing unknowns reset.
    Unknown(u8),
}

impl InputCodeAliases {
    /// Classify a raw `0x60` value against the configured alias maps.
    #[must_use]
    pub fn classify(&self, code: u8) -> InputSourceObservation {
        if code == self.local_read || code == self.local_write {
            return InputSourceObservation::Local;
        }
        if self.peer_read == Some(code) || self.peer_write == Some(code) {
            return InputSourceObservation::Peer;
        }
        InputSourceObservation::Unknown(code)
    }
}

/// Outcome of one input-source observation fed through the symmetric debounce
/// path (gain and loss both deferred).
///
/// The poll task logs disagreement / deferred signals from this struct and only
/// sends an `OwnershipPoll` control message when `committed_prior_owned` is
/// `Some(_)`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InputObservationOutcome {
    /// The verdict that was committed on this observation, plus the prior
    /// verdict. `Some(prior)` means a real ownership transition was committed
    /// and the rules engine should be re-consulted; `None` means the cached
    /// verdict was held (gain or loss was deferred or reads disagreed).
    pub committed_prior_owned: Option<bool>,
    /// `Some(pending_count)` when a potential loss was observed but is still
    /// pending further confirming reads (the cached verdict is still owned).
    pub deferred_loss_count: Option<u32>,
    /// `Some(pending_count)` when a potential gain was observed but is still
    /// pending further confirming reads (the cached verdict is still not-owned).
    pub deferred_gain_count: Option<u32>,
    /// `Some(previous_code)` when the freshly observed code disagreed with the
    /// last successful observation for this display. The disagreement signal
    /// lets the operator distinguish "poll is healthy" from "the bus is
    /// returning inconsistent values" without parsing the cache.
    pub disagreement_with: Option<u8>,
    /// Previous raw code when the readback changed during a contested hold; `None` otherwise.
    pub contested_readback_changed: Option<u8>,
    /// `true` only on the transition that entered the contested safety state.
    pub entered_contested: bool,
    /// `true` only on the observation that cleared a settled contested state.
    pub settled: bool,
    /// `true` once when a confirmed local input returns after a peer sighting
    /// that did not last long enough to commit an ownership loss.
    pub observed_return: bool,
}

/// Whether a peer input was seen before this display lost its owned verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerSighting {
    /// No uncommitted peer sighting is pending.
    NotSeen,
    /// A peer sighting awaits confirmation that the panel has returned.
    Seen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputReadInterruption {
    None,
    Skipped,
    Unknown,
}

/// Last known ownership and readback state for one shared display.
#[derive(Debug, Clone, PartialEq)]
pub struct CoordRecord {
    /// Whether this instance may currently control the display.
    pub owned: bool,
    /// A physical gain awaits its no-wake transition in the rules engine.
    refused_gain: RefusedGain,
    /// Whether any input-source read has succeeded since this record was seeded.
    pub has_successful_input_read: bool,
    /// Last successfully observed input-source code.
    pub input_code: Option<u8>,
    /// Panel state observed alongside the last successful input-source read.
    pub panel_state: Option<PanelState>,
    /// Number of input-source read failures since the last valid observation.
    /// Unrecognized input codes and skipped reads do not add to this count.
    pub consecutive_failures: u32,
    input_read_interruption: InputReadInterruption,
    /// Consecutive agreeing observations toward a pending verdict change.
    /// Tracks both gain and loss. Reset to 0 on any raw-code disagreement
    /// or on return-to-current-verdict readings.
    pub pending_transition_count: u32,
    /// The raw code being tracked for the pending transition.
    /// `None` when no transition is pending. Repeated identical codes confirm
    /// the transition; differing codes reset the count to 1.
    pub pending_transition_code: Option<u8>,
    /// Whether the peer input was observed while this record remained owned.
    pub peer_seen_while_owned: PeerSighting,
    /// Consecutive local input readings since the most recent peer sighting.
    pub return_confirm_count: u32,
    /// Last successful observation's raw input code; used to detect
    /// disagreements between consecutive successful reads (issue #134).
    pub last_observed_code: Option<u8>,
    /// Whether transition churn has made this display unsafe to control.
    pub contested: bool,
    /// Last raw input-code change observed while contested.
    pub last_raw_change: Option<Instant>,
    /// Recent committed ownership transitions, oldest first.
    pub transition_times: VecDeque<Instant>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum RefusedGain {
    #[default]
    None,
    Pending,
}

impl CoordRecord {
    fn seeded() -> Self {
        Self {
            owned: false,
            refused_gain: RefusedGain::None,
            has_successful_input_read: false,
            input_code: None,
            panel_state: None,
            consecutive_failures: 0,
            input_read_interruption: InputReadInterruption::None,
            pending_transition_count: 0,
            pending_transition_code: None,
            peer_seen_while_owned: PeerSighting::NotSeen,
            return_confirm_count: 0,
            last_observed_code: None,
            contested: false,
            last_raw_change: None,
            transition_times: VecDeque::new(),
        }
    }

    /// Whether a read failed or returned an unknown code since the last valid observation.
    #[must_use]
    pub fn has_unusable_input_since_success(&self) -> bool {
        self.consecutive_failures > 0
            || self.input_read_interruption == InputReadInterruption::Unknown
    }

    /// Whether a failed, unknown, or skipped read prevents reuse of the last observation.
    #[must_use]
    pub fn is_input_observation_stale(&self) -> bool {
        self.consecutive_failures > 0 || self.input_read_interruption != InputReadInterruption::None
    }
}

fn record_flap_transition(
    record: &mut CoordRecord,
    outcome: &mut InputObservationOutcome,
    policy: OwnershipFlapPolicy,
    now: Instant,
    prior_owned: bool,
) {
    record.transition_times.push_back(now);
    while record
        .transition_times
        .front()
        .is_some_and(|transition| now.saturating_duration_since(*transition) > policy.window)
    {
        let _ = record.transition_times.pop_front();
    }
    let transition_count = u32::try_from(record.transition_times.len()).unwrap_or(u32::MAX);
    if transition_count >= policy.threshold.max(2) {
        record.contested = true;
        record.owned = false;
        record.last_raw_change = Some(now);
        record.pending_transition_count = 0;
        record.pending_transition_code = None;
        record.peer_seen_while_owned = PeerSighting::NotSeen;
        record.return_confirm_count = 0;
        outcome.entered_contested = true;
        if !prior_owned {
            // A gain that trips the limiter is net no ownership change.
            outcome.committed_prior_owned = None;
        }
    }
}

fn record_success_state(record: &mut CoordRecord, observed: u8, panel_state: Option<PanelState>) {
    record.has_successful_input_read = true;
    record.input_code = Some(observed);
    record.panel_state = panel_state;
    record.consecutive_failures = 0;
    record.input_read_interruption = InputReadInterruption::None;
    record.last_observed_code = Some(observed);
}

fn record_local_return(
    record: &mut CoordRecord,
    confirmations: u32,
    outcome: &mut InputObservationOutcome,
) {
    if record.peer_seen_while_owned == PeerSighting::Seen {
        record.return_confirm_count = record.return_confirm_count.saturating_add(1);
        if record.return_confirm_count >= confirmations.max(1) {
            // A confirmed panel return after a peer sighting is observable
            // even when debounce never committed the brief ownership loss.
            outcome.observed_return = true;
            record.peer_seen_while_owned = PeerSighting::NotSeen;
            record.return_confirm_count = 0;
        }
    }
}

fn record_disagreement(
    record: &mut CoordRecord,
    observed: u8,
    outcome: &mut InputObservationOutcome,
) {
    // Different raw codes cannot collude to commit a pending transition.
    if let Some(previous_code) = record.last_observed_code
        && previous_code != observed
    {
        outcome.disagreement_with = Some(previous_code);
        record.pending_transition_count = 0;
        record.pending_transition_code = None;
    }
}

fn record_contested_observation(
    record: &mut CoordRecord,
    observed: u8,
    panel_state: Option<PanelState>,
    policy: OwnershipFlapPolicy,
    now: Instant,
) -> InputObservationOutcome {
    record.owned = false;
    let previous_code = record.last_observed_code;
    if record.last_observed_code != Some(observed) {
        record.last_raw_change = Some(now);
    }
    let settled = record
        .last_raw_change
        .is_none_or(|last| now.saturating_duration_since(last) >= policy.settle);
    let mut outcome = InputObservationOutcome::default();
    if previous_code != Some(observed) {
        outcome.contested_readback_changed = previous_code;
    }
    if settled {
        record.contested = false;
        record.transition_times.clear();
        record.last_raw_change = None;
        record.pending_transition_count = 0;
        record.pending_transition_code = None;
        outcome.settled = true;
    }
    record.peer_seen_while_owned = PeerSighting::NotSeen;
    record.return_confirm_count = 0;
    record_success_state(record, observed, panel_state);
    outcome
}

/// Cloneable, daemon-lifetime cache of shared-display ownership verdicts.
#[derive(Clone, Debug)]
pub struct CoordinationHandle {
    #[doc(hidden)]
    pub records: Arc<RwLock<HashMap<DisplayId, CoordRecord>>>,
}

impl CoordinationHandle {
    /// Create a cache with a not-owned record for every shared display.
    #[must_use]
    pub fn new(shared: impl IntoIterator<Item = DisplayId>) -> Self {
        let records = shared
            .into_iter()
            .map(|display| (display, CoordRecord::seeded()))
            .collect();
        Self {
            records: Arc::new(RwLock::new(records)),
        }
    }

    /// Record a successful source-input read and return a changed prior verdict.
    ///
    /// Returns `Some(previous_owned)` only when the ownership verdict changed.
    /// Unknown displays are a no-op and return `None`: private displays are not
    /// cached, and a shared display can be removed concurrently with reload.
    ///
    /// This is the single-tick legacy path: `confirmations = 1` commits both
    /// gain and loss on the first reading. Callers exercising the debounce path
    /// should use [`Self::record_input_observation`] with their configured
    /// threshold.
    #[allow(clippy::must_use_candidate)] // existing single-tick callers (test setup) fire-and-forget
    pub fn record_success(
        &self,
        display: &DisplayId,
        observed: u8,
        expected: u8,
        panel_state: Option<PanelState>,
    ) -> Option<bool> {
        let aliases = InputCodeAliases {
            local_read: expected,
            local_write: expected,
            peer_read: None,
            peer_write: None,
        };
        self.record_input_observation(display, observed, &aliases, 1, panel_state)
            .committed_prior_owned
    }

    /// Record a successful source-input read through the symmetric debounce
    /// path (issue #134 extended to cover both gain and loss).
    ///
    /// Both ownership **gain** and **loss** are deferred — `confirmations`
    /// consecutive agreeing "mine" or "not-mine" readings are required before
    /// the verdict commits. Any raw-code disagreement between consecutive
    /// observations resets the pending counter and is surfaced through
    /// `disagreement_with`. This symmetric design prevents the panel from
    /// blanking on a corrupted read (loss is debounced) and prevents spurious
    /// wake cycles on transient "mine" readings from a garbled bus (gain is
    /// debounced).
    ///
    /// Differing unknown codes reset the pending transition; repeated identical
    /// unknowns may confirm a loss. A read failure (handled separately via
    /// [`Self::record_failure`]) never changes the verdict.
    ///
    /// Returns `InputObservationOutcome::default()` for unknown displays
    /// (private displays are never cached; a shared display can be removed
    /// concurrently with reload).
    #[must_use]
    pub fn record_input_observation(
        &self,
        display: &DisplayId,
        observed: u8,
        aliases: &InputCodeAliases,
        confirmations: u32,
        panel_state: Option<PanelState>,
    ) -> InputObservationOutcome {
        self.record_input_observation_at(
            display,
            InputObservation {
                refuse_gain: false,
                observed,
                aliases,
                panel_state,
            },
            confirmations,
            OwnershipFlapPolicy::disabled(),
            Instant::now(),
        )
    }

    /// Record a successful source-input read with an explicit clock and flap
    /// policy supplied by the poller.
    ///
    /// Once the committed transition rate reaches `policy.threshold` inside
    /// `policy.window`, contested ownership is forced not-owned. This prevents a
    /// flapping panel from advancing the render ladder while the peer may be
    /// using it. A verified local write uses [`Self::mark_owned_immediate`] and
    /// deliberately clears this state because it is first-hand proof.
    #[must_use]
    pub fn record_input_observation_at(
        &self,
        display: &DisplayId,
        observation: InputObservation<'_>,
        confirmations: u32,
        policy: OwnershipFlapPolicy,
        now: Instant,
    ) -> InputObservationOutcome {
        self.record_observation_at(display, Some(observation), confirmations, policy, now)
    }

    /// Feed positive connector replacement evidence through the ordinary loss
    /// debounce without fabricating a VCP read or counting it as input flapping.
    #[must_use]
    pub fn record_panel_mismatch_at(
        &self,
        display: &DisplayId,
        confirmations: u32,
        now: Instant,
    ) -> InputObservationOutcome {
        self.record_observation_at(
            display,
            None,
            confirmations,
            OwnershipFlapPolicy::disabled(),
            now,
        )
    }

    fn record_observation_at(
        &self,
        display: &DisplayId,
        observation: Option<InputObservation<'_>>,
        confirmations: u32,
        policy: OwnershipFlapPolicy,
        now: Instant,
    ) -> InputObservationOutcome {
        let mut records = self.records.write().unwrap_or_else(PoisonError::into_inner);
        let Some(record) = records.get_mut(display) else {
            return InputObservationOutcome::default();
        };
        let mut outcome = InputObservationOutcome::default();
        let is_input_read = observation.is_some();
        let refuse_gain = observation.as_ref().is_some_and(|input| input.refuse_gain);
        // The token is internal debounce state only; missing input evidence
        // must never update readback telemetry or produce a raw-code event.
        let (observed, classification, panel_state) =
            observation.map_or((0, InputSourceObservation::Unknown(0), None), |input| {
                (
                    input.observed,
                    input.aliases.classify(input.observed),
                    input.panel_state,
                )
            });

        if record.contested {
            if !is_input_read {
                return outcome;
            }
            // Contested means the panel's reported input is not trustworthy.
            // Fail closed: retaining owned=true could power off a panel the peer
            // is actively using.
            // The clearing observation only proves silence; the next observation
            // resumes ordinary debounce evaluation from a known not-owned state.
            return record_contested_observation(record, observed, panel_state, policy, now);
        }

        let prior_owned = record.owned;
        let is_local = matches!(classification, InputSourceObservation::Local);

        if is_input_read {
            record_disagreement(record, observed, &mut outcome);
        }

        match (prior_owned, is_local) {
            (false, false) => {
                // Verdict already matches the observation — no transition
                // candidate. Reset any pending state.
                record.pending_transition_count = 0;
                record.pending_transition_code = None;
            }
            (true, true) => {
                record.pending_transition_count = 0;
                record.pending_transition_code = None;
                record_local_return(record, confirmations, &mut outcome);
            }
            (false, true) => {
                // Candidate GAIN — heading toward owned.
                if record.pending_transition_code == Some(observed) {
                    record.pending_transition_count =
                        record.pending_transition_count.saturating_add(1);
                } else {
                    record.pending_transition_code = Some(observed);
                    record.pending_transition_count = 1;
                }
                let threshold = confirmations.max(1);
                if record.pending_transition_count >= threshold {
                    record.owned = true;
                    record.pending_transition_count = 0;
                    record.pending_transition_code = None;
                    outcome.committed_prior_owned = Some(prior_owned);
                } else {
                    outcome.deferred_gain_count = Some(record.pending_transition_count);
                }
            }
            (true, false) => {
                // Candidate LOSS — heading toward not-owned.
                if matches!(classification, InputSourceObservation::Peer) {
                    record.peer_seen_while_owned = PeerSighting::Seen;
                }
                if record.peer_seen_while_owned == PeerSighting::Seen {
                    record.return_confirm_count = 0;
                }
                if record.pending_transition_code == Some(observed) {
                    record.pending_transition_count =
                        record.pending_transition_count.saturating_add(1);
                } else {
                    record.pending_transition_code = Some(observed);
                    record.pending_transition_count = 1;
                }
                let threshold = confirmations.max(1);
                if record.pending_transition_count >= threshold {
                    record.owned = false;
                    record.refused_gain = RefusedGain::None;
                    record.peer_seen_while_owned = PeerSighting::NotSeen;
                    record.return_confirm_count = 0;
                    record.pending_transition_count = 0;
                    record.pending_transition_code = None;
                    outcome.committed_prior_owned = Some(prior_owned);
                } else {
                    outcome.deferred_loss_count = Some(record.pending_transition_count);
                }
            }
        }

        if is_input_read && outcome.committed_prior_owned.is_some() {
            record_flap_transition(record, &mut outcome, policy, now, prior_owned);
            if !record.owned {
                record.refused_gain = RefusedGain::None;
            }
        }

        if is_input_read {
            record_success_state(record, observed, panel_state);
        }
        if refuse_gain
            && record.owned
            && (outcome.observed_return || outcome.committed_prior_owned == Some(false))
        {
            record.refused_gain = RefusedGain::Pending;
        }
        outcome
    }

    /// Record an input-source read failure without changing the ownership verdict.
    ///
    /// Unknown displays are a no-op: private displays are not cached, and a
    /// shared display can be removed concurrently with reload.
    pub fn record_failure(&self, display: &DisplayId) {
        if let Some(record) = self
            .records
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .get_mut(display)
        {
            record.consecutive_failures = record.consecutive_failures.saturating_add(1);
        }
    }

    /// Mark the last input observation stale without changing the verdict or failure count.
    pub fn record_unknown_input(&self, display: &DisplayId) {
        self.record_input_interruption(display, InputReadInterruption::Unknown);
    }

    /// Keep switch guards from using cached evidence after a skipped read.
    pub fn record_skipped_input(&self, display: &DisplayId) {
        self.record_input_interruption(display, InputReadInterruption::Skipped);
    }

    fn record_input_interruption(&self, display: &DisplayId, kind: InputReadInterruption) {
        if let Some(record) = self
            .records
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .get_mut(display)
        {
            // A skip does not clear a pending recovery log for an unknown code.
            if record.input_read_interruption != InputReadInterruption::Unknown {
                record.input_read_interruption = kind;
            }
        }
    }

    /// Immediately mark a display as owned — called after a verified-successful
    /// local write (issue #139).  The machine has first-hand proof that it owns
    /// the panel; waiting for the debounced poll to independently rediscover
    /// this fact adds ~`loss_confirmations × poll_interval` of visible lag.
    ///
    /// The write-and-verify path is observation, not authority — the poll must
    /// still never cause a write.  This method feeds the *result* of a write the
    /// machine performed, which is a different category.
    ///
    /// Idempotent: if the display is already marked owned, this is a no-op.
    /// Unknown displays (private, or concurrently removed) are silently ignored.
    ///
    /// `verified_code` is the raw input-source code that was read back and
    /// verified to be the local input.  It is stored as `last_observed_code`
    /// so the next poll observation sees the same code and correctly enters
    /// the "no-change" reset path instead of triggering a spurious
    /// disagreement (issue #206).
    pub fn mark_owned_immediate(&self, display: &DisplayId, verified_code: u8) {
        let mut records = self.records.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(record) = records.get_mut(display) {
            record.owned = true;
            record.refused_gain = RefusedGain::None;
            record.contested = false;
            record.transition_times.clear();
            record.last_raw_change = None;
            // Clear any pending transition so the poller's subsequent
            // agreeing reads don't double-fire or register a disagreement.
            record.pending_transition_count = 0;
            record.pending_transition_code = None;
            record.peer_seen_while_owned = PeerSighting::NotSeen;
            record.return_confirm_count = 0;
            record.consecutive_failures = 0;
            record.input_read_interruption = InputReadInterruption::None;
            // Set to the verified local code so the next observation of the
            // same code correctly sees "no change" rather than a disagreement.
            record.last_observed_code = Some(verified_code);
        }
    }

    pub(crate) fn accept_refused_gain(&self, display: &DisplayId) -> bool {
        let mut records = self.records.write().unwrap_or_else(PoisonError::into_inner);
        records.get_mut(display).is_some_and(|record| {
            record.owned && std::mem::take(&mut record.refused_gain) == RefusedGain::Pending
        })
    }

    /// Reconcile shared displays after reload without resetting surviving records.
    pub fn reconcile_shared(&self, shared: impl IntoIterator<Item = DisplayId>) {
        let shared: HashSet<_> = shared.into_iter().collect();
        let mut records = self.records.write().unwrap_or_else(PoisonError::into_inner);
        records.retain(|display, _| shared.contains(display));
        for display in shared {
            records.entry(display).or_insert_with(CoordRecord::seeded);
        }
    }

    /// Return a point-in-time copy of every shared-display record.
    #[must_use]
    pub fn snapshot(&self) -> HashMap<DisplayId, CoordRecord> {
        self.records
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn is_unobserved_shared(&self, display: &DisplayId) -> bool {
        self.records
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(display)
            .is_some_and(|record| record.last_observed_code.is_none())
    }

    #[cfg(test)]
    pub(crate) fn seeded_ids(&self) -> Vec<DisplayId> {
        let mut displays: Vec<_> = self
            .records
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .cloned()
            .collect();
        displays.sort();
        displays
    }

    /// Whether any input-source read has succeeded since this display was seeded.
    /// Test-only observability — production ownership decisions must use
    /// [`CoordinationGate::owns`].
    #[doc(hidden)]
    #[must_use]
    pub fn has_successful_read(&self, display: &DisplayId) -> bool {
        self.records
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(display)
            .is_some_and(|record| record.has_successful_input_read)
    }
}

/// Ownership gate backed by the daemon-lifetime shared-display cache.
#[derive(Clone, Debug)]
pub struct CoordinationGate {
    handle: CoordinationHandle,
}

impl CoordinationGate {
    /// Create a gate that reads ownership verdicts from `handle`.
    #[must_use]
    pub fn new(handle: CoordinationHandle) -> Self {
        Self { handle }
    }
}

impl OwnershipGate for CoordinationGate {
    fn owns(&self, display: &DisplayId) -> bool {
        self.handle
            .records
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(display)
            .is_none_or(|record| record.owned && record.refused_gain == RefusedGain::None)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use super::{
        CoordinationGate, CoordinationHandle, InputCodeAliases, InputObservation,
        InputObservationOutcome, InputSourceObservation, OwnershipFlapPolicy,
    };
    use crate::ownership::OwnershipGate;
    use crate::traits::{PanelState, PowerState};
    use crate::types::DisplayId;

    fn display(id: &str) -> DisplayId {
        DisplayId(id.into())
    }

    /// Build aliases where only a single local-read code determines ownership.
    fn aliases(local: u8) -> InputCodeAliases {
        InputCodeAliases {
            local_read: local,
            local_write: local,
            peer_read: None,
            peer_write: None,
        }
    }

    fn flap_policy(threshold: u32) -> OwnershipFlapPolicy {
        OwnershipFlapPolicy {
            threshold,
            window: Duration::from_secs(120),
            settle: Duration::from_secs(60),
        }
    }

    fn observe_at(
        handle: &CoordinationHandle,
        display: &DisplayId,
        observed: u8,
        aliases: &InputCodeAliases,
        confirmations: u32,
        policy: OwnershipFlapPolicy,
        now: Instant,
    ) -> InputObservationOutcome {
        handle.record_input_observation_at(
            display,
            InputObservation {
                refuse_gain: false,
                observed,
                aliases,
                panel_state: None,
            },
            confirmations,
            policy,
            now,
        )
    }

    #[test]
    fn coordination_gate_seeds_every_shared_display_not_owned() {
        let gate = CoordinationGate::new(CoordinationHandle::new([display("aoc"), display("tv")]));

        assert!(
            !gate.owns(&display("aoc")),
            "an unobserved shared display is not owned"
        );
        assert!(!gate.owns(&display("tv")));
    }

    #[test]
    fn seeded_ids_proves_shared_entry_exists_before_first_poll() {
        let handle = CoordinationHandle::new([display("aoc")]);

        assert_eq!(handle.seeded_ids(), vec![display("aoc")]);
    }

    #[test]
    fn private_missing_entry_is_always_owned() {
        let gate = CoordinationGate::new(CoordinationHandle::new([display("aoc")]));

        assert!(gate.owns(&display("private")));
    }

    #[test]
    fn successful_other_input_changes_false_and_returns_previous_true() {
        let handle = CoordinationHandle::new([display("aoc")]);
        handle.mark_owned_immediate(&display("aoc"), 1);

        assert_eq!(
            handle.record_success(&display("aoc"), 2, 1, None),
            Some(true)
        );
        assert!(!CoordinationGate::new(handle).owns(&display("aoc")));
    }

    #[test]
    fn transient_failure_holds_false_verdict() {
        let handle = CoordinationHandle::new([display("aoc")]);
        handle.mark_owned_immediate(&display("aoc"), 1);
        handle.record_success(&display("aoc"), 2, 1, None);

        handle.record_failure(&display("aoc"));
        handle.record_failure(&display("aoc"));

        assert!(!CoordinationGate::new(handle).owns(&display("aoc")));
    }

    #[test]
    fn cold_start_failure_and_unknown_preserve_not_owned() {
        let handle = CoordinationHandle::new([display("aoc")]);

        handle.record_failure(&display("aoc"));
        handle.record_unknown_input(&display("aoc"));

        assert!(!CoordinationGate::new(handle.clone()).owns(&display("aoc")));
        assert!(!handle.has_successful_read(&display("aoc")));
    }

    #[test]
    fn input_read_recovery_clears_the_failure_streak() {
        let id = display("aoc");
        let handle = CoordinationHandle::new([id.clone()]);
        handle.record_success(&id, 1, 1, None);
        handle.record_failure(&id);
        handle.record_failure(&id);

        assert!(
            handle.has_successful_read(&id),
            "the first good read remains recorded"
        );
        assert_eq!(
            handle.snapshot()[&id].consecutive_failures,
            2,
            "both failed reads count"
        );
        handle.record_success(&id, 1, 1, None);
        assert_eq!(handle.snapshot()[&id].consecutive_failures, 0);
    }

    #[test]
    fn reload_reconcile_retains_survivors_seeds_additions_and_drops_removed() {
        let aoc = display("aoc");
        let tv = display("tv");
        let projector = display("projector");
        let handle = CoordinationHandle::new([aoc.clone(), tv]);
        handle.record_success(
            &aoc,
            2,
            1,
            Some(PanelState {
                power: Some(PowerState::On),
                brightness: Some(42),
            }),
        );
        handle.record_failure(&aoc);
        handle.record_failure(&aoc);
        let survivor = handle.snapshot()[&aoc].clone();

        handle.reconcile_shared([aoc.clone(), projector.clone()]);

        assert_eq!(handle.seeded_ids(), vec![aoc.clone(), projector.clone()]);
        assert_eq!(handle.snapshot()[&aoc], survivor);
        assert!(!CoordinationGate::new(handle.clone()).owns(&aoc));
        assert!(!CoordinationGate::new(handle.clone()).owns(&projector));
        assert!(!handle.has_successful_read(&projector));
        assert!(CoordinationGate::new(handle).owns(&display("tv")));
    }

    #[test]
    fn poisoned_cache_recovers_for_read_and_write() {
        let handle = CoordinationHandle::new([display("aoc")]);
        handle.mark_owned_immediate(&display("aoc"), 1);
        let poisoned = Arc::clone(&handle.records);
        let thread = std::thread::spawn(move || {
            let _guard = poisoned.write().expect("lock is initially healthy");
            panic!("poison the cache");
        });
        assert!(thread.join().is_err());

        assert!(CoordinationGate::new(handle.clone()).owns(&display("aoc")));
        assert_eq!(
            handle.record_success(&display("aoc"), 2, 1, None),
            Some(true)
        );
        assert!(!CoordinationGate::new(handle).owns(&display("aoc")));
    }

    // ── input-code aliases ────────────────────────────────────────────

    #[test]
    fn local_read_and_write_codes_both_classify_as_local() {
        let a = InputCodeAliases {
            local_read: 0x10,
            local_write: 0x15,
            peer_read: None,
            peer_write: None,
        };
        assert_eq!(a.classify(0x10), InputSourceObservation::Local);
        assert_eq!(a.classify(0x15), InputSourceObservation::Local);
    }

    #[test]
    fn peer_read_and_write_codes_classify_as_peer() {
        let a = InputCodeAliases {
            local_read: 0x10,
            local_write: 0x10,
            peer_read: Some(0x20),
            peer_write: Some(0x25),
        };
        assert_eq!(a.classify(0x20), InputSourceObservation::Peer);
        assert_eq!(a.classify(0x25), InputSourceObservation::Peer);
    }

    #[test]
    fn unrecognised_code_is_unknown_with_raw_value_preserved() {
        let a = aliases(0x10);
        assert_eq!(a.classify(0xFF), InputSourceObservation::Unknown(0xFF));
        // On the AOC panel, a garbled read returns 0x00 — we must preserve it.
        assert_eq!(a.classify(0x00), InputSourceObservation::Unknown(0x00));
    }

    #[test]
    fn local_takes_precedence_over_peer_when_codes_overlap() {
        // Degenerate but possible: both local and peer claim the same raw code.
        // Local wins so a machine always recognises its own input.
        let a = InputCodeAliases {
            local_read: 0x10,
            local_write: 0x10,
            peer_read: Some(0x10),
            peer_write: None,
        };
        assert_eq!(a.classify(0x10), InputSourceObservation::Local);
    }

    // ── symmetric debounce ────────────────────────────────────────────

    /// Ownership **gain** is now symmetrically debounced with loss — a single
    /// "mine" reading no longer commits a gain. This test FAILS on the pre-Task7
    /// eager-gain code and proves the behavioral change.
    #[test]
    fn observation_gain_requires_confirmations() {
        let handle = CoordinationHandle::new([display("aoc")]);
        let aoc = display("aoc");
        let aliases = aliases(0x11);

        assert!(!handle.snapshot()[&aoc].owned);

        // A single "mine" reading must NOT immediately flip the verdict — gain
        // is now debounced symmetrically with loss (confirmations = 3).
        let outcome = handle.record_input_observation(&aoc, 0x11, &aliases, 3, None);
        assert_eq!(
            outcome.committed_prior_owned, None,
            "gain must be deferred, not eager"
        );
        assert_eq!(outcome.deferred_gain_count, Some(1));
        assert!(
            !handle.snapshot()[&aoc].owned,
            "verdict must stay not-owned until gain confirmations reached"
        );

        // Second confirming "mine" — still deferred.
        let outcome = handle.record_input_observation(&aoc, 0x11, &aliases, 3, None);
        assert_eq!(outcome.committed_prior_owned, None);
        assert_eq!(outcome.deferred_gain_count, Some(2));
        assert!(!handle.snapshot()[&aoc].owned);

        // Third confirming "mine" — gain committed.
        let outcome = handle.record_input_observation(&aoc, 0x11, &aliases, 3, None);
        assert_eq!(outcome.committed_prior_owned, Some(false));
        assert_eq!(outcome.deferred_gain_count, None);
        assert!(handle.snapshot()[&aoc].owned);
    }

    #[test]
    fn brief_peer_tenure_then_confirmed_return_reports_observed_return() {
        let aoc = display("aoc");
        let handle = CoordinationHandle::new([aoc.clone()]);
        handle.mark_owned_immediate(&aoc, 0x11);
        let al = InputCodeAliases {
            peer_read: Some(0x12),
            ..aliases(0x11)
        };
        let now = Instant::now();
        let peer = observe_at(&handle, &aoc, 0x12, &al, 3, flap_policy(8), now);
        assert!(!peer.observed_return);
        assert_eq!(peer.committed_prior_owned, None);
        assert!(handle.snapshot()[&aoc].owned);

        for reading in 1..=4 {
            let outcome = observe_at(
                &handle,
                &aoc,
                0x11,
                &al,
                3,
                flap_policy(8),
                now + Duration::from_secs(reading),
            );
            assert_eq!(
                outcome.observed_return,
                reading == 3,
                "local reading {reading}"
            );
            assert_eq!(outcome.committed_prior_owned, None);
            assert!(handle.snapshot()[&aoc].owned);
        }
    }

    #[test]
    fn unknown_code_does_not_arm_observed_return() {
        let aoc = display("aoc");
        let handle = CoordinationHandle::new([aoc.clone()]);
        handle.mark_owned_immediate(&aoc, 0x11);
        let al = InputCodeAliases {
            peer_read: Some(0x12),
            ..aliases(0x11)
        };
        let now = Instant::now();
        let _ = observe_at(&handle, &aoc, 0xff, &al, 3, flap_policy(8), now);
        for n in 1..=4 {
            let result = observe_at(
                &handle,
                &aoc,
                0x11,
                &al,
                3,
                flap_policy(8),
                now + Duration::from_secs(n),
            );
            assert!(!result.observed_return);
        }
    }

    #[test]
    fn mark_owned_immediate_clears_pending_observed_return() {
        let aoc = display("aoc");
        let handle = CoordinationHandle::new([aoc.clone()]);
        handle.mark_owned_immediate(&aoc, 0x11);
        let al = InputCodeAliases {
            peer_read: Some(0x12),
            ..aliases(0x11)
        };
        let now = Instant::now();
        let _ = observe_at(&handle, &aoc, 0x12, &al, 3, flap_policy(8), now);
        handle.mark_owned_immediate(&aoc, 0x11);
        for n in 1..=3 {
            let result = observe_at(
                &handle,
                &aoc,
                0x11,
                &al,
                3,
                flap_policy(8),
                now + Duration::from_secs(n),
            );
            assert!(!result.observed_return);
        }
    }

    #[test]
    fn committed_loss_then_gain_reports_only_the_committed_gain() {
        let aoc = display("aoc");
        let handle = CoordinationHandle::new([aoc.clone()]);
        handle.mark_owned_immediate(&aoc, 0x11);
        let al = InputCodeAliases {
            peer_read: Some(0x12),
            ..aliases(0x11)
        };
        let now = Instant::now();
        for n in 0..3 {
            let result = observe_at(
                &handle,
                &aoc,
                0x12,
                &al,
                3,
                flap_policy(8),
                now + Duration::from_secs(n),
            );
            assert!(!result.observed_return);
            assert_eq!(result.committed_prior_owned, (n == 2).then_some(true));
        }
        assert_eq!(
            handle.snapshot()[&aoc].peer_seen_while_owned,
            super::PeerSighting::NotSeen
        );
        assert_eq!(handle.snapshot()[&aoc].return_confirm_count, 0);
        for n in 3..6 {
            let result = observe_at(
                &handle,
                &aoc,
                0x11,
                &al,
                3,
                flap_policy(8),
                now + Duration::from_secs(n),
            );
            assert!(!result.observed_return);
            assert_eq!(result.committed_prior_owned, (n == 5).then_some(false));
        }
    }

    #[test]
    fn observed_return_restarts_count_when_peer_reappears() {
        let aoc = display("aoc");
        let handle = CoordinationHandle::new([aoc.clone()]);
        handle.mark_owned_immediate(&aoc, 0x11);
        let al = InputCodeAliases {
            peer_read: Some(0x12),
            ..aliases(0x11)
        };
        let now = Instant::now();
        for (n, code) in [0x12, 0x11, 0x11, 0x12, 0x11, 0x11, 0x11, 0x11]
            .into_iter()
            .enumerate()
        {
            let result = observe_at(
                &handle,
                &aoc,
                code,
                &al,
                3,
                flap_policy(8),
                now + Duration::from_secs(n as u64),
            );
            assert_eq!(result.observed_return, n == 6, "observation {n}");
            assert_eq!(result.committed_prior_owned, None);
            assert!(handle.snapshot()[&aoc].owned);
        }
    }

    #[test]
    fn contested_entry_clears_pending_observed_return() {
        let aoc = display("aoc");
        let handle = CoordinationHandle::new([aoc.clone()]);
        handle.mark_owned_immediate(&aoc, 0x11);
        let al = InputCodeAliases {
            peer_read: Some(0x12),
            ..aliases(0x11)
        };
        let policy = flap_policy(2);
        let now = Instant::now();
        for n in 0..3 {
            let result = observe_at(
                &handle,
                &aoc,
                0x12,
                &al,
                3,
                policy,
                now + Duration::from_secs(n),
            );
            assert!(!result.observed_return);
        }
        for n in 3..6 {
            let result = observe_at(
                &handle,
                &aoc,
                0x11,
                &al,
                3,
                policy,
                now + Duration::from_secs(n),
            );
            assert!(!result.observed_return);
        }
        assert!(handle.snapshot()[&aoc].contested);
        // The contested hold must not interpret subsequent local reads as a return.
        for n in 6..10 {
            let result = observe_at(
                &handle,
                &aoc,
                0x11,
                &al,
                3,
                policy,
                now + Duration::from_secs(n),
            );
            assert!(!result.observed_return);
        }
        assert_eq!(
            handle.snapshot()[&aoc].peer_seen_while_owned,
            super::PeerSighting::NotSeen
        );
    }

    /// A Local reading with a different raw code (e.g. 0x15 write alias vs
    /// 0x10 read alias) still classifies as Local and contributes to gain.
    #[test]
    fn first_deferred_gain_records_the_input_in_the_snapshot() {
        let id = display("aoc");
        let handle = CoordinationHandle::new([id.clone()]);
        handle.record_success(&id, 2, 1, None);

        let gain = handle.record_input_observation(&id, 1, &aliases(1), 2, None);
        assert_eq!(gain.deferred_gain_count, Some(1));
        assert_eq!(
            handle.snapshot()[&id].pending_transition_code,
            Some(1),
            "the snapshot identifies the pending gain input"
        );
    }

    #[test]
    fn observation_gain_across_local_alias_codes() {
        let handle = CoordinationHandle::new([display("aoc")]);
        let aoc = display("aoc");
        let aliases = InputCodeAliases {
            local_read: 0x10,
            local_write: 0x15,
            peer_read: None,
            peer_write: None,
        };

        // Drive to not-owned.
        handle.mark_owned_immediate(&aoc, 0x10);
        for _ in 0..3 {
            let _ = handle.record_input_observation(&aoc, 0x12, &aliases, 3, None);
        }
        assert!(!handle.snapshot()[&aoc].owned);

        // 0x10 (local read alias) — gain pending 1/3.
        let outcome = handle.record_input_observation(&aoc, 0x10, &aliases, 3, None);
        assert_eq!(outcome.deferred_gain_count, Some(1));

        // 0x15 (local write alias) — raw code differs → disagreement resets
        // the pending transition, but classification is still Local → a fresh
        // pending-gain counter starts at 1.
        let outcome = handle.record_input_observation(&aoc, 0x15, &aliases, 3, None);
        assert_eq!(outcome.deferred_gain_count, Some(1));
        assert_eq!(outcome.disagreement_with, Some(0x10));
        assert!(!handle.snapshot()[&aoc].owned);
    }

    // ── loss debounce preserved — issue #134 anchor tests ─────────────

    /// Stray garbled read embedded in an owned sequence does not flip the
    /// verdict — a single misread of `0x60` while the input is still ours
    /// must not blank the panel. Anchored on the live #134 journal evidence
    /// (six direct `ddcutil getvcp 60` samples were stable sl=0x0f while the
    /// daemon was logging garbled values).
    #[test]
    fn garbled_read_in_owned_sequence_does_not_change_verdict() {
        let handle = CoordinationHandle::new([display("aoc")]);
        let aoc = display("aoc");
        let al = aliases(0x11);
        handle.mark_owned_immediate(&aoc, 0x11);

        // owned: 0x11 (mine), 0x11 (mine), 0x99 (garbled stray), 0x11 (mine)
        let outcome = handle.record_input_observation(&aoc, 0x11, &al, 3, None);
        assert!(outcome.committed_prior_owned.is_none());
        let outcome = handle.record_input_observation(&aoc, 0x11, &al, 3, None);
        assert!(outcome.committed_prior_owned.is_none());
        let outcome = handle.record_input_observation(&aoc, 0x99, &al, 3, None);
        // A single stray "not mine" must NOT commit a loss — only the pending
        // counter advances. The verdict stays owned.
        assert_eq!(outcome.committed_prior_owned, None);
        assert_eq!(outcome.deferred_loss_count, Some(1));
        // Garbled code disagrees with the last observation → emit a disagreement
        // signal so the operator learns something was off.
        assert_eq!(outcome.disagreement_with, Some(0x11));
        assert!(handle.snapshot()[&aoc].owned);

        // A subsequent "mine" reading resets the pending counter and holds the
        // verdict — never blanks. The return-to-mine also disagrees with the
        // garbled observation, so the disagreement signal fires here too.
        let outcome = handle.record_input_observation(&aoc, 0x11, &al, 3, None);
        assert_eq!(outcome.committed_prior_owned, None);
        assert_eq!(outcome.deferred_loss_count, None);
        assert_eq!(outcome.disagreement_with, Some(0x99));
        assert!(handle.snapshot()[&aoc].owned);
    }

    /// Sustained transition (the input really did switch) commits exactly one
    /// loss after `confirmations` consecutive agreeing "not mine" readings.
    /// Subsequent stable "not mine" readings do NOT emit further changes.
    #[test]
    fn sustained_other_input_commits_exactly_one_loss() {
        let handle = CoordinationHandle::new([display("aoc")]);
        let aoc = display("aoc");
        let al = aliases(0x11);
        handle.mark_owned_immediate(&aoc, 0x11);

        // First not-mine reading — counter advances, verdict still owned.
        let outcome = handle.record_input_observation(&aoc, 0x12, &al, 3, None);
        assert_eq!(outcome.committed_prior_owned, None);
        assert_eq!(outcome.deferred_loss_count, Some(1));
        assert!(handle.snapshot()[&aoc].owned);

        // Second consecutive agreeing not-mine reading — still pending.
        let outcome = handle.record_input_observation(&aoc, 0x12, &al, 3, None);
        assert_eq!(outcome.committed_prior_owned, None);
        assert_eq!(outcome.deferred_loss_count, Some(2));
        assert!(handle.snapshot()[&aoc].owned);

        // Third consecutive agreeing not-mine reading — the verdict flips once.
        let outcome = handle.record_input_observation(&aoc, 0x12, &al, 3, None);
        assert_eq!(outcome.committed_prior_owned, Some(true));
        assert_eq!(outcome.deferred_loss_count, None);
        assert!(!handle.snapshot()[&aoc].owned);

        // A fourth consecutive agreeing not-mine reading — already not owned,
        // no further transition. The pending counter must reset.
        let outcome = handle.record_input_observation(&aoc, 0x12, &al, 3, None);
        assert_eq!(outcome.committed_prior_owned, None);
        assert_eq!(outcome.deferred_loss_count, None);
        assert!(!handle.snapshot()[&aoc].owned);
    }

    /// Disagreement between consecutive not-mine codes (e.g., the bus returned
    /// two different non-matching codes in a row) must hold the prior verdict —
    /// neither commit a loss nor advance the pending counter past the
    /// freshly-observed disagreement. Anchored on the #134 cross-machine DDC
    /// traffic pattern where successful-but-wrong reads vary.
    #[test]
    fn disagreeing_not_mine_reads_hold_prior_verdict() {
        let handle = CoordinationHandle::new([display("aoc")]);
        let aoc = display("aoc");
        let al = aliases(0x11);
        handle.mark_owned_immediate(&aoc, 0x11);

        // Garbled reading #1: pending=1, no commitment.
        let outcome = handle.record_input_observation(&aoc, 0x12, &al, 3, None);
        assert_eq!(outcome.deferred_loss_count, Some(1));
        assert!(handle.snapshot()[&aoc].owned);

        // Garbled reading #2 with a DIFFERENT not-mine code: counter resets to
        // 1 (fresh disagreement), verdict stays owned.
        let outcome = handle.record_input_observation(&aoc, 0x13, &al, 3, None);
        assert_eq!(outcome.committed_prior_owned, None);
        assert_eq!(outcome.deferred_loss_count, Some(1));
        assert_eq!(outcome.disagreement_with, Some(0x12));
        assert!(handle.snapshot()[&aoc].owned);

        // A third agreeing garbled reading of 0x13 advances the counter to 2,
        // still below the 3-confirmation threshold — verdict still owned.
        let outcome = handle.record_input_observation(&aoc, 0x13, &al, 3, None);
        assert_eq!(outcome.deferred_loss_count, Some(2));
        assert_eq!(outcome.disagreement_with, None);
        assert!(handle.snapshot()[&aoc].owned);
    }

    /// Differing unknown codes (classify as `Unknown(0x99)` then
    /// `Unknown(0xAA)`) must RESET the pending transition — repeated identical
    /// unknowns may confirm a loss, but differing garbled values must not.
    #[test]
    fn observation_differing_unknown_codes_reset_pending_transition() {
        let handle = CoordinationHandle::new([display("aoc")]);
        let aoc = display("aoc");
        let al = aliases(0x11);
        handle.mark_owned_immediate(&aoc, 0x11);

        // Unknown(0x99) — candidate loss, pending=1.
        let outcome = handle.record_input_observation(&aoc, 0x99, &al, 3, None);
        assert_eq!(outcome.deferred_loss_count, Some(1));
        assert!(handle.snapshot()[&aoc].owned);

        // Unknown(0xAA) — differs from pending 0x99 → resets, pending=1 fresh.
        let outcome = handle.record_input_observation(&aoc, 0xAA, &al, 3, None);
        assert_eq!(outcome.deferred_loss_count, Some(1));
        assert_eq!(outcome.disagreement_with, Some(0x99));
        assert!(handle.snapshot()[&aoc].owned);
    }

    /// Repeated identical unknown codes confirm a loss at the threshold.
    #[test]
    fn observation_repeated_identical_unknown_codes_confirm_loss() {
        let handle = CoordinationHandle::new([display("aoc")]);
        let aoc = display("aoc");
        let al = aliases(0x11);
        handle.mark_owned_immediate(&aoc, 0x11);

        // Unknown(0xFE) × 3
        let outcome = handle.record_input_observation(&aoc, 0xFE, &al, 3, None);
        assert_eq!(outcome.deferred_loss_count, Some(1));
        let outcome = handle.record_input_observation(&aoc, 0xFE, &al, 3, None);
        assert_eq!(outcome.deferred_loss_count, Some(2));
        let outcome = handle.record_input_observation(&aoc, 0xFE, &al, 3, None);
        assert_eq!(outcome.committed_prior_owned, Some(true));
        assert!(!handle.snapshot()[&aoc].owned);
    }

    /// A read failure does not change the verdict — hold-last invariant.
    #[test]
    fn connector_mismatch_and_peer_readback_do_not_confirm_each_other() {
        let id = display("aoc");
        let handle = CoordinationHandle::new([id.clone()]);
        let al = InputCodeAliases {
            peer_read: Some(2),
            ..aliases(1)
        };
        let now = Instant::now();
        handle.mark_owned_immediate(&id, 1);

        let mismatch = handle.record_panel_mismatch_at(&id, 2, now);
        assert_eq!(
            mismatch.deferred_loss_count,
            Some(1),
            "one connector mismatch starts loss confirmation"
        );
        assert_eq!(handle.snapshot()[&id].input_code, None);

        let peer = handle.record_input_observation(&id, 2, &al, 2, None);
        assert_eq!(
            peer.deferred_loss_count,
            Some(1),
            "peer readback starts its own loss confirmation"
        );
        assert!(handle.snapshot()[&id].owned);
        let peer = handle.record_input_observation(&id, 2, &al, 2, None);
        assert_eq!(peer.committed_prior_owned, Some(true));
    }

    #[test]
    fn observation_read_failure_holds_verdict() {
        let handle = CoordinationHandle::new([display("aoc")]);
        let aoc = display("aoc");
        let al = aliases(0x11);

        // Drive to not-owned.
        handle.mark_owned_immediate(&aoc, 0x11);
        for _ in 0..3 {
            let _ = handle.record_input_observation(&aoc, 0x12, &al, 3, None);
        }
        assert!(!handle.snapshot()[&aoc].owned);

        // Read failures do not change the verdict.
        handle.record_failure(&aoc);
        handle.record_failure(&aoc);
        handle.record_failure(&aoc);
        assert!(!handle.snapshot()[&aoc].owned);
    }

    /// Single-not-mine commits a loss when `confirmations == 1` —
    /// preserves the legacy one-tick semantics for setups that explicitly
    /// opt out of debouncing.
    #[test]
    fn loss_confirmations_one_preserves_legacy_single_tick_semantics() {
        let handle = CoordinationHandle::new([display("aoc")]);
        let aoc = display("aoc");
        let al = aliases(0x11);
        handle.mark_owned_immediate(&aoc, 0x11);

        let outcome = handle.record_input_observation(&aoc, 0x12, &al, 1, None);
        assert_eq!(outcome.committed_prior_owned, Some(true));
        assert!(!handle.snapshot()[&aoc].owned);
    }

    /// Single-mine commits a gain when `confirmations == 1` —
    /// preserves the legacy one-tick semantics.
    #[test]
    fn gain_confirmations_one_preserves_legacy_single_tick_semantics() {
        let handle = CoordinationHandle::new([display("aoc")]);
        let aoc = display("aoc");
        let al = aliases(0x11);

        // Drive to not-owned with confirmations=1.
        handle.mark_owned_immediate(&aoc, 0x11);
        let _ = handle.record_input_observation(&aoc, 0x12, &al, 1, None);
        assert!(!handle.snapshot()[&aoc].owned);

        // Single mine reading with confirmations=1 commits gain.
        let outcome = handle.record_input_observation(&aoc, 0x11, &al, 1, None);
        assert_eq!(outcome.committed_prior_owned, Some(false));
        assert!(handle.snapshot()[&aoc].owned);
    }

    /// Disagreement detected on a transition from owned to mine after a garbled
    /// window — the fresh "mine" reading disagrees with the last observed code
    /// (the garbled one) and must reset the pending counter while leaving the
    /// verdict untouched (it was never flipped during the garble).
    #[test]
    fn return_to_mine_after_garbled_window_holds_verdict_and_resets_counter() {
        let handle = CoordinationHandle::new([display("aoc")]);
        let aoc = display("aoc");
        let al = aliases(0x11);
        handle.mark_owned_immediate(&aoc, 0x11);

        let _ = handle.record_input_observation(&aoc, 0x99, &al, 3, None); // garbled #1
        let _ = handle.record_input_observation(&aoc, 0x9a, &al, 3, None); // garbled #2 (differs)
        let outcome = handle.record_input_observation(&aoc, 0x11, &al, 3, None);
        // 0x11 disagrees with the last observed 0x9a, the verdict was never
        // flipped, and the counter must reset to 0.
        assert_eq!(outcome.committed_prior_owned, None);
        assert_eq!(outcome.deferred_loss_count, None);
        assert_eq!(outcome.deferred_gain_count, None);
        assert_eq!(outcome.disagreement_with, Some(0x9a));
        assert!(handle.snapshot()[&aoc].owned);
    }

    /// Ownership gain is debounced with the same confirmations threshold as loss.
    /// Three confirming "mine" readings commit the gain; fewer do not.
    #[test]
    fn observation_gain_is_debounced_with_confirmations() {
        let handle = CoordinationHandle::new([display("aoc")]);
        let aoc = display("aoc");
        let al = aliases(0x11);

        // Drive to not-owned.
        handle.mark_owned_immediate(&aoc, 0x11);
        for _ in 0..3 {
            let _ = handle.record_input_observation(&aoc, 0x12, &al, 3, None);
        }
        assert!(!handle.snapshot()[&aoc].owned);

        // First "mine" — pending gain, no commit.
        let outcome = handle.record_input_observation(&aoc, 0x11, &al, 3, None);
        assert_eq!(outcome.committed_prior_owned, None);
        assert_eq!(outcome.deferred_gain_count, Some(1));

        // Second "mine" — still pending.
        let outcome = handle.record_input_observation(&aoc, 0x11, &al, 3, None);
        assert_eq!(outcome.committed_prior_owned, None);
        assert_eq!(outcome.deferred_gain_count, Some(2));
        assert!(!handle.snapshot()[&aoc].owned);

        // Third "mine" — gain committed.
        let outcome = handle.record_input_observation(&aoc, 0x11, &al, 3, None);
        assert_eq!(outcome.committed_prior_owned, Some(false));
        assert_eq!(outcome.deferred_gain_count, None);
        assert!(handle.snapshot()[&aoc].owned);
    }

    /// Regression test for issue #206: `mark_owned_immediate` must set
    /// `last_observed_code` to the verified code so the next local poll
    /// observation matches and does not trigger a spurious disagreement
    /// against the peer-owned era's code.
    #[test]
    fn mark_owned_immediate_accepts_verified_code_to_avoid_spurious_disagreement() {
        let handle = CoordinationHandle::new([display("aoc")]);
        let aoc = display("aoc");
        let al = aliases(0x11); // local code

        // Drive the record into a peer-owned state with a known last code.
        // First, make it not-owned via loss path.
        handle.mark_owned_immediate(&aoc, 0x11);
        for _ in 0..3 {
            let _ = handle.record_input_observation(&aoc, 0x22, &al, 3, None); // peer code
        }
        assert!(!handle.snapshot()[&aoc].owned);

        // Manually set the last observed code to simulate the peer-owned era
        // (stale code from before we owned the display).
        {
            let mut records = handle.records.write().unwrap();
            if let Some(rec) = records.get_mut(&aoc) {
                rec.last_observed_code = Some(0x22); // stale peer-era code
            }
        }

        // Call mark_owned_immediate with the verified local code (the #139
        // immediate-ownership path).  This sets last_observed_code to the
        // verified local code, so the next observation of the same code does
        // NOT trigger a spurious disagreement.
        handle.mark_owned_immediate(&aoc, 0x11); // verified local code

        // Feed the next local observation — must NOT trigger disagreement.
        let outcome = handle.record_input_observation(&aoc, 0x11, &al, 3, None);
        assert!(
            outcome.disagreement_with.is_none(),
            "local observation after mark_owned_immediate must not disagree, \
             but got disagreement_with={:?}",
            outcome.disagreement_with
        );
        // Since last_observed_code now equals the observed code, this is a
        // "no change" observation — pending transitions reset, no gain/loss
        // path is entered, so deferred_gain_count is None.
        assert_eq!(
            outcome.deferred_gain_count, None,
            "no-change observation should not start a pending gain"
        );
        // After mark_owned_immediate the display IS owned (immediate-ownership path).
        // The next local observation does NOT disagree (verified code was accepted)
        // and does NOT start a new pending gain (no-change path).
        assert!(
            handle.snapshot()[&aoc].owned,
            "display should be owned after mark_owned_immediate"
        );
    }

    #[test]
    fn standby_flap_enters_contested_once_and_forces_not_owned() {
        let handle = CoordinationHandle::new([display("aoc")]);
        let aoc = display("aoc");
        let al = aliases(0x0f);
        handle.mark_owned_immediate(&aoc, 0x0f);
        let policy = flap_policy(8);
        let mut now = Instant::now();
        let mut contested_edges = 0;

        // Each side holds for four 2s polls. Three agreeing observations commit
        // the ordinary debounce, so this models the 6–10s standby flap rather
        // than a single corrupted VCP read.
        for observed in [0x10, 0x0f, 0x10, 0x0f, 0x10, 0x0f, 0x10, 0x0f] {
            for _ in 0..4 {
                let outcome = observe_at(&handle, &aoc, observed, &al, 3, policy, now);
                contested_edges += u32::from(outcome.entered_contested);
                now += Duration::from_secs(2);
            }
        }

        let record = &handle.snapshot()[&aoc];
        assert!(record.contested);
        assert!(
            !record.owned,
            "a contested panel must be treated as not owned"
        );
        assert_eq!(
            contested_edges, 1,
            "contested is an edge, not a per-poll event"
        );

        for _ in 0..4 {
            let outcome = observe_at(&handle, &aoc, 0x0f, &al, 3, policy, now);
            assert!(!outcome.entered_contested);
            assert!(!handle.snapshot()[&aoc].owned);
            now += Duration::from_secs(2);
        }
    }

    #[test]
    fn contested_entry_publishes_loss_but_not_a_discarded_gain() {
        let id = display("aoc");
        let al = aliases(1);
        let now = Instant::now();
        for (threshold, codes, expected_prior) in
            [(2, &[2, 1][..], None), (3, &[2, 1, 2][..], Some(true))]
        {
            let handle = CoordinationHandle::new([id.clone()]);
            handle.mark_owned_immediate(&id, 1);
            let policy = flap_policy(threshold);
            let (&last_code, preceding) = codes.split_last().unwrap();
            for &code in preceding {
                assert!(!observe_at(&handle, &id, code, &al, 1, policy, now).entered_contested);
            }

            let outcome = observe_at(&handle, &id, last_code, &al, 1, policy, now);
            assert!(outcome.entered_contested);
            assert_eq!(
                outcome.committed_prior_owned, expected_prior,
                "only a net loss publishes a verdict change on contested entry"
            );
            assert!(!handle.snapshot()[&id].owned);
        }
    }

    #[test]
    fn contested_hold_forces_not_owned_even_if_seeded_owned() {
        let handle = CoordinationHandle::new([display("aoc")]);
        let aoc = display("aoc");
        let al = aliases(0x0f);
        let policy = flap_policy(8);
        let now = Instant::now();

        {
            let mut records = handle.records.write().unwrap();
            let record = records.get_mut(&aoc).unwrap();
            record.owned = true;
            record.contested = true;
            record.transition_times.push_back(now);
        }

        let outcome = observe_at(&handle, &aoc, 0x0f, &al, 3, policy, now);

        assert!(!outcome.settled);
        assert!(handle.snapshot()[&aoc].contested);
        assert!(!handle.snapshot()[&aoc].owned);
    }

    #[test]
    fn contested_flap_continues_without_settling() {
        let handle = CoordinationHandle::new([display("aoc")]);
        let aoc = display("aoc");
        let al = aliases(0x0f);
        handle.mark_owned_immediate(&aoc, 0x0f);
        let policy = flap_policy(8);
        let start = Instant::now();

        for (offset, observed) in [0x10, 0x0f, 0x10, 0x0f, 0x10, 0x0f, 0x10, 0x0f]
            .into_iter()
            .enumerate()
        {
            let outcome = observe_at(
                &handle,
                &aoc,
                observed,
                &al,
                1,
                policy,
                start + Duration::from_secs(offset as u64),
            );
            assert!(!outcome.settled);
        }
        assert!(handle.snapshot()[&aoc].contested);

        for offset in 8..=8 + policy.settle.as_secs() * 3 {
            let observed = if offset % 2 == 0 { 0x10 } else { 0x0f };
            let outcome = observe_at(
                &handle,
                &aoc,
                observed,
                &al,
                1,
                policy,
                start + Duration::from_secs(offset),
            );
            assert!(!outcome.settled, "contested flap settled at {offset}s");
            assert!(handle.snapshot()[&aoc].contested);
        }
    }

    #[test]
    fn contested_settles_after_last_raw_change() {
        let handle = CoordinationHandle::new([display("aoc")]);
        let aoc = display("aoc");
        let al = aliases(0x0f);
        handle.mark_owned_immediate(&aoc, 0x0f);
        let policy = flap_policy(8);
        let start = Instant::now();

        for (offset, observed) in [0x10, 0x0f, 0x10, 0x0f, 0x10, 0x0f, 0x10, 0x0f]
            .into_iter()
            .enumerate()
        {
            let _ = observe_at(
                &handle,
                &aoc,
                observed,
                &al,
                1,
                policy,
                start + Duration::from_secs(offset as u64),
            );
        }
        let entry = start + Duration::from_secs(7);
        let last_change = entry + Duration::from_secs(30);
        let _ = observe_at(&handle, &aoc, 0x10, &al, 1, policy, last_change);

        let before_settle = observe_at(
            &handle,
            &aoc,
            0x10,
            &al,
            1,
            policy,
            (last_change + policy.settle)
                .checked_sub(Duration::from_secs(1))
                .unwrap(),
        );
        assert!(!before_settle.settled);
        let settled = observe_at(
            &handle,
            &aoc,
            0x10,
            &al,
            1,
            policy,
            last_change + policy.settle,
        );
        assert!(settled.settled);
    }

    #[test]
    fn contested_single_spurious_read_resets_settle_clock() {
        let handle = CoordinationHandle::new([display("aoc")]);
        let aoc = display("aoc");
        let al = aliases(0x0f);
        handle.mark_owned_immediate(&aoc, 0x0f);
        let policy = flap_policy(8);
        let start = Instant::now();

        for (offset, observed) in [0x10, 0x0f, 0x10, 0x0f, 0x10, 0x0f, 0x10, 0x0f]
            .into_iter()
            .enumerate()
        {
            let _ = observe_at(
                &handle,
                &aoc,
                observed,
                &al,
                1,
                policy,
                start + Duration::from_secs(offset as u64),
            );
        }
        let entry = start + Duration::from_secs(7);
        let spurious = (entry + policy.settle)
            .checked_sub(Duration::from_secs(5))
            .unwrap();
        let _ = observe_at(&handle, &aoc, 0x10, &al, 1, policy, spurious);
        let not_yet = observe_at(
            &handle,
            &aoc,
            0x10,
            &al,
            1,
            policy,
            (spurious + policy.settle)
                .checked_sub(Duration::from_secs(1))
                .unwrap(),
        );
        assert!(!not_yet.settled);
        let settled = observe_at(
            &handle,
            &aoc,
            0x10,
            &al,
            1,
            policy,
            spurious + policy.settle,
        );
        assert!(settled.settled);
    }

    #[test]
    fn contested_readback_change_reports_previous_code_once() {
        let handle = CoordinationHandle::new([display("aoc")]);
        let aoc = display("aoc");
        let al = aliases(0x0f);
        handle.mark_owned_immediate(&aoc, 0x0f);
        let policy = flap_policy(8);
        let start = Instant::now();

        for (offset, observed) in [0x10, 0x0f, 0x10, 0x0f, 0x10, 0x0f, 0x10, 0x0f]
            .into_iter()
            .enumerate()
        {
            let _ = observe_at(
                &handle,
                &aoc,
                observed,
                &al,
                1,
                policy,
                start + Duration::from_secs(offset as u64),
            );
        }

        let same = observe_at(
            &handle,
            &aoc,
            0x0f,
            &al,
            1,
            policy,
            start + Duration::from_secs(8),
        );
        assert_eq!(same.contested_readback_changed, None);
        let changed = observe_at(
            &handle,
            &aoc,
            0x10,
            &al,
            1,
            policy,
            start + Duration::from_secs(9),
        );
        assert_eq!(changed.contested_readback_changed, Some(0x0f));
        let repeated = observe_at(
            &handle,
            &aoc,
            0x10,
            &al,
            1,
            policy,
            start + Duration::from_secs(10),
        );
        assert_eq!(repeated.contested_readback_changed, None);
    }

    #[test]
    fn human_kvm_round_trips_do_not_enter_contested() {
        let handle = CoordinationHandle::new([display("aoc")]);
        let aoc = display("aoc");
        let al = aliases(0x0f);
        handle.mark_owned_immediate(&aoc, 0x0f);
        let policy = flap_policy(8);
        let mut now = Instant::now();

        // Three human round-trips spread over five minutes are normal KVM use,
        // not a repeating standby flap.
        for _ in 0..3 {
            let loss = observe_at(&handle, &aoc, 0x10, &al, 1, policy, now);
            assert_eq!(loss.committed_prior_owned, Some(true));
            assert!(!loss.entered_contested);
            now += Duration::from_secs(50);

            let gain = observe_at(&handle, &aoc, 0x0f, &al, 1, policy, now);
            assert_eq!(gain.committed_prior_owned, Some(false));
            assert!(!gain.entered_contested);
            now += Duration::from_secs(50);
        }

        assert!(!handle.snapshot()[&aoc].contested);
        assert!(handle.snapshot()[&aoc].owned);
    }

    #[test]
    fn flap_window_includes_the_boundary_and_expires_older_transitions() {
        let id = display("aoc");
        let al = aliases(0x0f);
        let policy = flap_policy(2);
        let start = Instant::now();

        for (elapsed, should_contest) in [
            (policy.window, true),
            (policy.window + Duration::from_millis(1), false),
        ] {
            let handle = CoordinationHandle::new([id.clone()]);
            handle.mark_owned_immediate(&id, 0x0f);
            let loss = observe_at(&handle, &id, 0x10, &al, 1, policy, start);
            assert_eq!(loss.committed_prior_owned, Some(true));

            let gain = observe_at(&handle, &id, 0x0f, &al, 1, policy, start + elapsed);
            assert_eq!(
                gain.entered_contested, should_contest,
                "flap window classification at {elapsed:?}"
            );
        }
    }

    #[test]
    fn contested_clears_after_settle_then_next_observation_can_gain() {
        let handle = CoordinationHandle::new([display("aoc")]);
        let aoc = display("aoc");
        let al = aliases(0x0f);
        handle.mark_owned_immediate(&aoc, 0x0f);
        let policy = flap_policy(2);
        let start = Instant::now();

        let _ = observe_at(&handle, &aoc, 0x10, &al, 1, policy, start);
        let tripped = observe_at(
            &handle,
            &aoc,
            0x0f,
            &al,
            1,
            policy,
            start + Duration::from_secs(2),
        );
        assert!(tripped.entered_contested);
        assert!(handle.snapshot()[&aoc].contested);

        let not_yet = observe_at(
            &handle,
            &aoc,
            0x0f,
            &al,
            1,
            policy,
            start + Duration::from_secs(4),
        );
        assert!(
            !not_yet.settled,
            "the settle window must not clear immediately"
        );
        assert!(handle.snapshot()[&aoc].contested);

        let settled = observe_at(
            &handle,
            &aoc,
            0x0f,
            &al,
            1,
            policy,
            start + Duration::from_secs(2) + policy.settle,
        );
        assert!(settled.settled);
        assert!(!handle.snapshot()[&aoc].contested);
        assert!(!handle.snapshot()[&aoc].owned);

        let gain = observe_at(
            &handle,
            &aoc,
            0x0f,
            &al,
            1,
            policy,
            start + Duration::from_secs(4) + policy.settle,
        );
        assert!(!gain.settled, "settled must be emitted once");
        assert_eq!(gain.committed_prior_owned, Some(false));
        assert!(handle.snapshot()[&aoc].owned);
    }

    #[test]
    fn verified_write_clears_contested_and_transition_history() {
        let handle = CoordinationHandle::new([display("aoc")]);
        let aoc = display("aoc");
        let al = aliases(0x0f);
        handle.mark_owned_immediate(&aoc, 0x0f);
        let policy = flap_policy(2);
        let start = Instant::now();

        let _ = observe_at(&handle, &aoc, 0x10, &al, 1, policy, start);
        let _ = observe_at(
            &handle,
            &aoc,
            0x0f,
            &al,
            1,
            policy,
            start + Duration::from_secs(2),
        );
        assert!(handle.snapshot()[&aoc].contested);

        handle.mark_owned_immediate(&aoc, 0x0f);

        let record = &handle.snapshot()[&aoc];
        assert!(!record.contested);
        assert_eq!(record.transition_times, VecDeque::<Instant>::new());
        assert!(record.owned);
    }

    #[test]
    fn flap_threshold_trips_on_exactly_the_configured_transition() {
        let handle = CoordinationHandle::new([display("aoc")]);
        let aoc = display("aoc");
        let al = aliases(0x0f);
        handle.mark_owned_immediate(&aoc, 0x0f);
        let policy = flap_policy(crate::config::defaults::COORDINATION_FLAP_THRESHOLD);
        let mut now = Instant::now();

        for transition in 0..policy.threshold - 1 {
            let observed = if transition % 2 == 0 { 0x10 } else { 0x0f };
            let outcome = observe_at(&handle, &aoc, observed, &al, 1, policy, now);
            assert!(!outcome.entered_contested);
            now += Duration::from_secs(2);
        }
        assert!(!handle.snapshot()[&aoc].contested);

        let observed = if (policy.threshold - 1).is_multiple_of(2) {
            0x10
        } else {
            0x0f
        };
        let outcome = observe_at(&handle, &aoc, observed, &al, 1, policy, now);
        assert!(outcome.entered_contested);
        assert!(handle.snapshot()[&aoc].contested);
        assert!(!handle.snapshot()[&aoc].owned);
    }
}
