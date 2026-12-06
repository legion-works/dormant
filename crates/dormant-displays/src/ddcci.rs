//! `ddcci` display controller — blanks monitors via DDC/CI VCP commands.
//!
//! Platform-neutral by design (Task 6): this is the ONE `ddcci` controller,
//! not a parallel per-OS family. It talks to displays exclusively
//! through [`crate::vcp_ops::VcpOps`]; only that trait's `RealVcp`
//! implementation is platform-gated (Linux I²C-dev, macOS's vendored
//! `ddc-macos` fork — see `vendor/ddc-macos/README.dormant.md` — and
//! Windows's `ddc-winapi` Monitor Configuration API). Every byte this
//! module sends or interprets (VCP 0x10, 0xD6, 0xC0, the
//! saved-brightness/rollback state machine below) is identical on all three.
//!
//! The controller exposes two blank modes:
//!
//! - `BrightnessZero` — set VCP code 0x10 (brightness) to 0, then verify
//!   the write landed via a readback; a failed verification rolls back to
//!   the saved operator level before returning the original error (see
//!   `DdcciController::verify_brightness_zero_write`). Always available.
//!   This is the audio-preserving fallback for monitors.
//! - `PowerOff` — set VCP code 0xD6 (power) to 0x05 (off). Only available
//!   after `probe` confirms the display supports 0xD6.
//!
//! ## Matching
//!
//! The `ddc_display` config key is a **case-sensitive substring** match against
//! the display's identifier string (e.g. `"DELL"` matches
//! `"i2c-dev:56 DEL DELL U2723QE"`). An empty or absent matcher auto-selects
//! the single detected display; zero or multiple matches produce a probe error.

use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::Duration;

use async_trait::async_trait;
use dormant_core::error::{DormantError, E_DISPLAY_IO};
use dormant_core::traits::{
    DisplayController, InputSourceReadback, InputSourceTarget, WakeVerification,
};
use dormant_core::types::{BlankMode, CmdFailure};

use crate::ddc_lock::{PanelLock, PanelLocks};
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
use crate::vcp_ops::RealVcp;
use crate::vcp_ops::{INPUT_SOURCE_SKIPPED, VCP_SKIPPED, VcpOps, VcpPriority};

// ── VCP code constants ─────────────────────────────────────────────────────────

/// VCP code for brightness (continuous, 0–100).
const VCP_BRIGHTNESS: u8 = 0x10;

/// VCP code for power control (D6 — optional feature).
const VCP_POWER: u8 = 0xD6;

/// VCP code for cumulative display usage time (MCCS "Display Usage Time").
/// The value can exceed 16 bits, so it is read via
/// [`crate::vcp_ops::VcpOps::get_vcp_raw`] and decoded per
/// [`decode_usage_hours`] rather than the plain `get_vcp` u16 path.
const VCP_USAGE_HOURS: u8 = 0xC0;

/// VCP code for the currently active input source.
const VCP_INPUT_SOURCE: u8 = 0x60;

/// D6 value: display on.
const D6_ON: u16 = 0x01;

/// D6 value: display off.
const D6_OFF: u16 = 0x05;

/// D6 values MCCS defines for a panel that is not on: 0x02 standby,
/// 0x03 suspend, 0x04 off (DPM) and 0x05 off (hard). A panel need not report
/// back the exact value written: an AOC AG326UZD on HDMI reads 0x04 after a
/// 0x05 write while its panel is dark.
const D6_OFF_STATES: std::ops::RangeInclusive<u16> = 0x02..=0x05;

// ── DdcciController ────────────────────────────────────────────────────────────

/// Internal mutable state discovered during [`probe`].
#[derive(Debug, Default)]
struct DdcState {
    /// The ident string of the matched display (set during probe).
    ///
    /// Doubles as this controller's **canonical panel-lock key** (spec
    /// §4.3): ddc-hi's `Display::info` identifier string
    /// (`backend:id manufacturer model_name`) is already stable and unique
    /// per physical panel within a process, which is exactly the property
    /// [`crate::ddc_lock::PanelLocks::get`] needs — a real EDID-derived
    /// identity type does not exist elsewhere in this codebase, so re-using
    /// the existing matcher identity avoids inventing a second, redundant
    /// one. Two `DdcciController`s that probe to the same `ident_string`
    /// (e.g. across a config reload) resolve to the same `Arc<PanelLock>`
    /// by construction, via the shared `PanelLocks` registry.
    matched_ident: Option<String>,
    /// This panel's serialization lock, resolved from `matched_ident` via
    /// the shared [`PanelLocks`] registry during [`DdcciController::probe`].
    /// `None` until probed — mirrors `matched_ident`'s lifecycle exactly,
    /// so every VCP-touching method that checks one also has the other.
    panel_lock: Option<Arc<PanelLock>>,
    /// Whether VCP code 0xD6 (power) is supported.
    d6_supported: bool,
    /// Saved brightness value from the first `blank(BrightnessZero)` call.
    /// `None` means no blank has happened yet (wake uses config default).
    saved_brightness: Option<u16>,
    /// The actual blank mode of the last successful `blank()` — read by
    /// `wake()` to decide whether to restore brightness. Recorded AFTER
    /// success so a failed blank doesn't poison the wake path.
    ///
    /// `None` means no blank has happened yet (daemon just started /
    /// reloaded); wake falls through to [`DdcciController::configured_primary_mode`].
    last_blank_mode: Option<BlankMode>,
    last_power_on: Option<tokio::time::Instant>,
    /// The EDID-derived cross-machine claim identity (spec F5), derived from
    /// the matched display's EDID text fields during `probe` — independent of
    /// `matched_ident` (which carries the machine-local bus prefix). `None`
    /// before `probe()` or when the panel exposed no EDID manufacturer/model.
    claim_identity: Option<String>,
}

/// Display controller that blanks/wakes monitors via DDC/CI VCP commands.
///
/// ## Blank modes
///
/// | Mode | VCP | Always available? |
/// |---|---|---|
/// | `BrightnessZero` | 0x10 → 0 | Yes |
/// | `PowerOff` | 0xD6 → 0x05 | Only after probe confirms D6 support |
///
/// ## Matching
///
/// If `matcher` is `None` and exactly one DDC/CI display is detected, it is
/// auto-selected. If `matcher` is `Some(pattern)`, the display whose
/// `ident_string` contains `pattern` as a **case-sensitive substring** is
/// selected. Zero matches or multiple matches (without a matcher) produce a
/// probe error.
pub struct DdcciController {
    matcher: Option<String>,
    restore_brightness: u8,
    /// Configured primary blank mode — sourced from
    /// [`dormant_core::config::schema::DisplayConfig::primary_blank_mode`].
    /// Used by `wake()` as the fallback when `last_blank_mode` is `None`
    /// (daemon restart / reload). A `PowerOff`-primary display that wakes
    /// before any blank has run must still hit the D6-on path, not the
    /// brightness-restore path.
    configured_primary_mode: BlankMode,
    ops: Arc<dyn VcpOps>,
    /// The process- (or test-)wide panel-lock registry. Stored here, not
    /// resolved to a single `Arc<PanelLock>` at construction, because the
    /// canonical key isn't known until [`probe`](DisplayController::probe)
    /// derives it from the matched display.
    locks: Arc<PanelLocks>,
    state: StdMutex<DdcState>,
}

impl DdcciController {
    /// Build a new `DdcciController` with real DDC/CI hardware access.
    ///
    /// `locks` is the daemon's single process-wide [`PanelLocks`] registry
    /// (spec §4.3) — shared across every controller and every config-reload
    /// generation so the same physical panel always resolves to the same
    /// `Arc<PanelLock>`.
    ///
    /// Available on Linux (I²C-dev), macOS (the vendored `ddc-macos` fork
    /// backing `RealVcp` — see `vendor/ddc-macos/README.dormant.md`), and
    /// Windows (`ddc-winapi`).
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    #[must_use]
    pub fn new(
        matcher: Option<String>,
        restore_brightness: u8,
        configured_primary_mode: BlankMode,
        locks: &Arc<PanelLocks>,
    ) -> Self {
        Self {
            matcher,
            restore_brightness,
            configured_primary_mode,
            ops: Arc::new(RealVcp::new()),
            locks: Arc::clone(locks),
            state: StdMutex::new(DdcState::default()),
        }
    }

    /// Build a `DdcciController` with a custom `VcpOps` implementation
    /// (used by tests to inject a fake). See [`Self::new`] for the `locks`
    /// contract.
    #[must_use]
    pub fn with_ops(
        matcher: Option<String>,
        restore_brightness: u8,
        configured_primary_mode: BlankMode,
        ops: Arc<dyn VcpOps>,
        locks: &Arc<PanelLocks>,
    ) -> Self {
        Self {
            matcher,
            restore_brightness,
            configured_primary_mode,
            ops,
            locks: Arc::clone(locks),
            state: StdMutex::new(DdcState::default()),
        }
    }

    /// Test-only accessor: read the configured primary mode the registry
    /// wired in. Used by the registry-path test that asserts end-to-end
    /// config → controller wiring (mirrors `SamsungTizenController::configured_primary_mode`).
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn configured_primary_mode(&self) -> BlankMode {
        self.configured_primary_mode
    }

    /// Test-only accessor: the panel lock this controller resolved during
    /// probe (`None` if not yet probed). Used by the pin (e) test proving
    /// two controller instances built against the SAME [`PanelLocks`]
    /// registry, for the same panel identity, resolve to ONE
    /// `Arc<PanelLock>`.
    #[cfg(test)]
    pub(crate) fn panel_lock_for_test(&self) -> Option<Arc<PanelLock>> {
        self.state.lock().unwrap().panel_lock.clone()
    }

    /// Find the matching display from an enumerated list.
    ///
    /// The match is a **case-sensitive substring** check against each display's
    /// `ident_string`. Returns a reference to the matched display's
    /// [`crate::vcp_ops::VcpDisplayInfo`], or an error.
    fn find_match<'a>(
        matcher: Option<&String>,
        displays: &'a [crate::vcp_ops::VcpDisplayInfo],
    ) -> Result<&'a crate::vcp_ops::VcpDisplayInfo, DormantError> {
        match matcher {
            Some(pattern) => {
                let matched_displays: Vec<&crate::vcp_ops::VcpDisplayInfo> = displays
                    .iter()
                    .filter(|d| d.ident_string.contains(pattern.as_str()))
                    .collect();
                match matched_displays.len() {
                    0 => Err(DormantError::DisplayIo {
                        controller: "ddcci".into(),
                        detail: format!(
                            "no DDC/CI display matches pattern '{pattern}' \
                             (found {} display(s) total)",
                            displays.len()
                        ),
                    }),
                    1 => Ok(matched_displays[0]),
                    _ => Err(DormantError::DisplayIo {
                        controller: "ddcci".into(),
                        detail: format!(
                            "multiple DDC/CI displays match pattern '{pattern}'; \
                             use a more specific ddc_display pattern",
                        ),
                    }),
                }
            }
            None => match displays.len() {
                0 => Err(DormantError::DisplayIo {
                    controller: "ddcci".into(),
                    detail: "no DDC/CI displays detected".into(),
                }),
                1 => Ok(&displays[0]),
                n => Err(DormantError::DisplayIo {
                    controller: "ddcci".into(),
                    detail: format!(
                        "{n} DDC/CI displays detected — set ddc_display to \
                         select one",
                    ),
                }),
            },
        }
    }
}

impl DdcciController {
    /// Literal controller name — grep-stable, matches the `ddcci` config type.
    const NAME: &'static str = "ddcci";

    /// The probe body, callable from `&self` (the trait's `probe` takes
    /// `&mut self` purely by signature; all state lives behind the mutex).
    ///
    /// Kept separate so command paths can lazily re-probe: a controller whose
    /// startup probe failed (panel held by the other machine, display link
    /// down, monitor asleep) must not stay dead until a daemon restart —
    /// observed live on the Mac: every switch failed with "controller not
    /// probed" until the process was kicked. See `ensure_probed`.
    async fn probe_now(&self) -> Result<(), DormantError> {
        // Retry knobs for the D6 detection probe — declared as items
        // before any statement to satisfy clippy::items-after-statements.
        const D6_RETRIES: usize = 3;
        const D6_RETRY_BACKOFF_MS: u64 = 50;

        // Order matters (spec §4.3): enumerate → match → derive the
        // canonical key → resolve THIS panel's lock → only then touch the
        // bus. Deriving the key before any transaction means every VCP
        // call this controller ever makes — including the very first one,
        // right below — is already serialized against every other
        // controller instance for the same physical panel.
        let displays = self.ops.list_displays().await;
        let (matched, claim_identity) = {
            let matched_info = Self::find_match(self.matcher.as_ref(), &displays)?;
            (
                matched_info.ident_string.clone(),
                matched_info.claim_identity(),
            )
        };
        let panel_lock = self.locks.get(&matched);

        // Test D6 power control support — the first physical VCP
        // transaction, always at command priority (probe is a one-time
        // startup call, never periodic sampling). Retry up to 2 extra times
        // (3 total) with a short backoff: a single transient VCP read error
        // under DDC bus contention (e.g. concurrent 0x60 coordination poll)
        // should not permanently drop PowerOff from supported_modes().

        let mut d6_ok = false;
        for attempt in 0..D6_RETRIES {
            let result = self
                .ops
                .get_vcp(&matched, VCP_POWER, &panel_lock, VcpPriority::Command)
                .await;
            if result.is_ok() {
                d6_ok = true;
                break;
            }
            if attempt + 1 < D6_RETRIES {
                tokio::time::sleep(Duration::from_millis(D6_RETRY_BACKOFF_MS)).await;
            }
        }

        if d6_ok {
            tracing::info!(
                event = "ddcci_probe",
                display = %matched,
                "DDC/CI display supports VCP 0xD6 power control",
            );
        } else {
            tracing::info!(
                event = "ddcci_probe",
                display = %matched,
                "DDC/CI display does not support VCP 0xD6 power control \
                 (falling back to brightness-zero only)",
            );
        }

        let mut state = self.state.lock().unwrap();
        state.matched_ident = Some(matched);
        state.panel_lock = Some(panel_lock);
        state.claim_identity = claim_identity;
        state.d6_supported = d6_ok;
        Ok(())
    }

    /// Return the probed `(ident, panel_lock)`, lazily re-probing when the
    /// startup probe failed or never ran.
    ///
    /// A failed startup probe is an environmental condition, not a permanent
    /// verdict: on a shared panel the display link is down whenever the other
    /// machine holds the input, so the daemon regularly boots unprobed. Every
    /// command entry point (blank/wake/switch) funnels through here so the
    /// first command after the panel becomes reachable heals the controller
    /// instead of failing with "controller not probed" until a restart.
    /// Emits `ddcci_lazy_probe` on a successful heal.
    async fn ensure_probed(&self) -> Result<(Arc<str>, Arc<PanelLock>), CmdFailure> {
        {
            let state = self.state.lock().unwrap();
            if let (Some(id), Some(lock)) = (&state.matched_ident, &state.panel_lock) {
                return Ok((Arc::from(id.as_str()), Arc::clone(lock)));
            }
        }

        match self.probe_now().await {
            Ok(()) => {
                let state = self.state.lock().unwrap();
                if let (Some(id), Some(lock)) = (&state.matched_ident, &state.panel_lock) {
                    tracing::info!(
                        event = "ddcci_lazy_probe",
                        display = %id,
                        "DDC/CI controller probed on demand after failed/missing startup probe",
                    );
                    Ok((Arc::from(id.as_str()), Arc::clone(lock)))
                } else {
                    Err(CmdFailure {
                        controller: Self::NAME.to_string(),
                        error: format!("{E_DISPLAY_IO}: controller not probed"),
                    })
                }
            }
            Err(e) => Err(CmdFailure {
                controller: Self::NAME.to_string(),
                error: format!("{E_DISPLAY_IO}: on-demand probe failed: {e}"),
            }),
        }
    }
}

#[async_trait]
impl DisplayController for DdcciController {
    fn name(&self) -> &'static str {
        Self::NAME
    }

    fn supported_modes(&self) -> Vec<BlankMode> {
        let state = self.state.lock().unwrap();
        let mut modes = vec![BlankMode::BrightnessZero];
        if state.d6_supported {
            modes.push(BlankMode::PowerOff);
        }
        modes
    }

    async fn probe(&mut self) -> Result<(), DormantError> {
        self.probe_now().await
    }

    async fn reprobe(&self) -> Result<(), DormantError> {
        self.probe_now().await
    }

    async fn is_available(&self) -> bool {
        let ident = {
            let state = self.state.lock().unwrap();
            match &state.matched_ident {
                Some(id) => id.clone(),
                None => return false,
            }
        };

        let displays = self.ops.list_displays().await;
        displays.iter().any(|d| d.ident_string == ident)
    }

    async fn blank(&self, mode: BlankMode) -> Result<(), CmdFailure> {
        let (ident, lock) = self.ensure_probed().await?;
        let ident = ident.to_string();
        let d6_supported = self.state.lock().unwrap().d6_supported;

        let result = match mode {
            BlankMode::BrightnessZero => {
                // Save current brightness, then set to 0. Both physical
                // transactions run at command priority — a blank is
                // always command-path work.
                let current = self
                    .ops
                    .get_vcp(&ident, VCP_BRIGHTNESS, &lock, VcpPriority::Command)
                    .await
                    .map_err(|e| CmdFailure {
                        controller: Self::NAME.to_string(),
                        error: format!("{E_DISPLAY_IO}: failed to read brightness: {e}"),
                    })?;

                self.ops
                    .set_vcp(&ident, VCP_BRIGHTNESS, 0, &lock, VcpPriority::Command)
                    .await
                    .map_err(|e| CmdFailure {
                        controller: Self::NAME.to_string(),
                        error: format!("{E_DISPLAY_IO}: failed to set brightness to 0: {e}"),
                    })?;

                // Post-write verification + rollback (Task 6 invariant): a
                // DDC write can silently fail to land (flaky I²C bus, loose
                // cable) — reading it back is the only way to know before
                // trusting the panel is actually dark. On verification
                // failure, roll back to the saved operator level in the
                // SAME transaction before returning the ORIGINAL error; see
                // `verify_brightness_zero_write` for the full contract.
                self.verify_brightness_zero_write(&ident, &lock, current)
                    .await?;

                // Only save on the FIRST blank — a second blank while already
                // blanked reads current=0 and would clobber the real saved
                // value, causing wake to restore 0 (stuck dark). A zero read
                // on the very first blank is also refused: a genuine zero
                // operator preference cannot be distinguished from blank
                // residue, and failing-toward-visible means the fallback
                // (config `restore_brightness`, validated ≥ 1) is always safe.
                let mut state = self.state.lock().unwrap();
                if state.saved_brightness.is_none() {
                    if current > 0 {
                        state.saved_brightness = Some(current);
                    } else {
                        tracing::debug!(
                            event = "brightness_zero_not_saved",
                            display = %ident,
                            "pre-blank brightness is 0 — not saving as operator level (fail-toward-visible)",
                        );
                    }
                }
                Ok(())
            }
            BlankMode::PowerOff => {
                if !d6_supported {
                    return Err(CmdFailure {
                        controller: Self::NAME.to_string(),
                        error: format!(
                            "{E_DISPLAY_IO}: VCP 0xD6 power control not supported \
                             on this display",
                        ),
                    });
                }
                self.ops
                    .set_vcp(&ident, VCP_POWER, D6_OFF, &lock, VcpPriority::Command)
                    .await
                    .map_err(|e| CmdFailure {
                        controller: Self::NAME.to_string(),
                        error: format!("{E_DISPLAY_IO}: failed to set power off: {e}"),
                    })?;
                // Each VCP transaction is serialized by the shared panel lock;
                // the lock is not held across this await pair. Another command
                // may therefore interleave, but any resulting false mismatch
                // fails toward fallback rather than silently leaving the panel
                // on. A panel that stops answering after D6_OFF is expected
                // during sleep, so only a verified still-on value escalates.
                self.verify_power_off_write(&ident, &lock).await?;
                Ok(())
            }
            BlankMode::ScreenOffAudioOn => Err(CmdFailure {
                controller: Self::NAME.to_string(),
                error: format!("{E_DISPLAY_IO}: unsupported blank mode {mode:?}"),
            }),
        };

        // Record the actual blank that succeeded — `wake()` reads this to
        // decide whether to write brightness. Recording AFTER success means
        // a failed blank doesn't poison the wake path (mirrors the
        // samsung-tizen pattern).
        if result.is_ok() {
            let mut state = self.state.lock().unwrap();
            // A successful non-brightness blank (#33: mode switch) leaves
            // any previously saved brightness stale — it describes a panel
            // state from a DIFFERENT blank cycle. Clear it BEFORE recording
            // `last_blank_mode` so the next `BrightnessZero` blank re-saves
            // fresh instead of skipping the save (its `is_none()` guard)
            // and later restoring the stale value on wake. A FAILED write
            // must NOT reach this arm (guarded by `result.is_ok()` above):
            // the prior successful brightness-zero state may still
            // describe the physical panel and remains the safest wake
            // fallback.
            if mode != BlankMode::BrightnessZero {
                state.saved_brightness = None;
            }
            state.last_blank_mode = Some(mode);
        }
        result
    }

    async fn wake(&self) -> Result<(), CmdFailure> {
        self.wake_with_verification(false).await.map(|_| ())
    }

    async fn wake_with_verification(
        &self,
        request_verification: bool,
    ) -> Result<Option<WakeVerification>, CmdFailure> {
        let (ident, lock) = self.ensure_probed().await?;
        let (d6_supported, effective_mode) = {
            let state = self.state.lock().unwrap();
            // Reverse whatever the LAST successful blank actually did.
            // `last_blank_mode.or(Some(configured_primary_mode))` means a
            // fresh daemon (no blank yet) still takes the configured
            // primary path; once any blank runs, that one is authoritative.
            let mode = state
                .last_blank_mode
                .unwrap_or(self.configured_primary_mode);
            (state.d6_supported, mode)
        };

        match effective_mode {
            BlankMode::PowerOff => {
                // A `PowerOff` blank never touched brightness — the panel
                // retained it across the power cycle. Wake does D6-on ONLY
                // and does NOT write brightness, so a user who tuned
                // brightness to e.g. 100 keeps 100 after every wake. (Live-
                // confirmed: this was clobbering brightness to the
                // config default — the operator's monitor resets to the
                // `restore_brightness` value on every presence-driven
                // wake.) Wake is command-path work — the wake-latency
                // invariant (spec §9#1) is exactly this ONE transaction.
                if d6_supported {
                    self.ops
                        .set_vcp(&ident, VCP_POWER, D6_ON, &lock, VcpPriority::Command)
                        .await
                        .map_err(|e| CmdFailure {
                            controller: Self::NAME.to_string(),
                            error: format!("{E_DISPLAY_IO}: failed to set power on: {e}"),
                        })?;
                    self.state.lock().unwrap().last_power_on = Some(tokio::time::Instant::now());
                    if request_verification {
                        return Ok(Some(self.wake_verification(ident, lock)));
                    }
                }
                Ok(None)
            }
            BlankMode::BrightnessZero => {
                // Brightness restore + the restart-safety-net fallback to
                // `restore_brightness` (operator-tuned config default)
                // when the saved value was lost across a restart.
                let restore = {
                    let state = self.state.lock().unwrap();
                    state
                        .saved_brightness
                        .unwrap_or(u16::from(self.restore_brightness))
                };

                // If D6 is supported, power on FIRST and propagate any
                // error. A failed D6-on must fail wake: a panel that was
                // physically powered off still ACKs the brightness restore
                // at the DDC level (the bus is alive, the monitor just
                // won't apply it), so swallowing the D6-on error turns
                // `wake()` into a false-success while the screen stays
                // black — the project's worst failure mode.
                //
                // Propagating is also what makes this safe in the wider
                // retry contract: `DisplayExecutor::wake`
                // (crates/dormant-displays/src/executor.rs) consumes the
                // per-controller `Err` as the trigger for its full safety
                // net — the wake retry burst (rounds × `wake_retry_backoff`
                // doubling per round), chain walk to the next fallback
                // controller, and a post-burst `reprobe()` + final retry
                // pass. A swallowed D6-on would short-circuit ALL of that
                // with a single `Ok(())` and leave a still-dark panel
                // behind it.
                if d6_supported {
                    self.ops
                        .set_vcp(&ident, VCP_POWER, D6_ON, &lock, VcpPriority::Command)
                        .await
                        .map_err(|e| CmdFailure {
                            controller: Self::NAME.to_string(),
                            error: format!("{E_DISPLAY_IO}: failed to set power on: {e}"),
                        })?;
                    self.state.lock().unwrap().last_power_on = Some(tokio::time::Instant::now());
                }

                // Restore brightness.
                self.ops
                    .set_vcp(&ident, VCP_BRIGHTNESS, restore, &lock, VcpPriority::Command)
                    .await
                    .map_err(|e| CmdFailure {
                        controller: Self::NAME.to_string(),
                        error: format!("{E_DISPLAY_IO}: failed to restore brightness: {e}"),
                    })?;

                // Clear saved_brightness so the NEXT blank cycle re-saves
                // fresh. Without this, a user who manually raises
                // brightness between cycles gets a stale restore. Reached
                // only on the fully-successful path above: a propagated
                // D6-on or brightness error returns before this point, so
                // a failed wake preserves the saved level for the next
                // blank to re-capture — clearing on a false-success would
                // leave an actually-dark panel with no recovery level.
                let mut state = self.state.lock().unwrap();
                state.saved_brightness = None;

                Ok(None)
            }
            BlankMode::ScreenOffAudioOn => Err(CmdFailure {
                controller: Self::NAME.to_string(),
                error: format!(
                    "{E_DISPLAY_IO}: wake does not support blank mode {effective_mode:?} \
                     for this controller"
                ),
            }),
        }
    }

    /// Read the panel state — brightness (VCP `0x10`, 0–100) and power
    /// (VCP `0xD6`, `0x01` → On, anything else → Standby).
    ///
    /// Command priority: this is the trait's original readback, used by
    /// `dormantctl doctor --exercise`, which must not be starved by a
    /// concurrent sampler tick.  See [`Self::read_state_sampled`] for the
    /// sampler-priority variant.
    async fn read_state(&self) -> Option<dormant_core::traits::PanelState> {
        self.read_state_at(VcpPriority::Command).await
    }

    /// Read the panel state at **sampler priority** (spec §4.3) — used by
    /// the periodic wear-tracking poll, which must yield instantly to any
    /// command-path caller rather than make one wait behind it.  Same
    /// decode logic as [`Self::read_state`]; only the panel-lock
    /// acquisition strategy differs (see [`crate::vcp_ops::VcpPriority`]).
    /// A skipped or failed read collapses to `None` — indistinguishable
    /// from a real readback failure, and never logged as a display
    /// failure, matching [`Self::read_state`]'s existing error handling.
    async fn read_state_sampled(&self) -> Option<dormant_core::traits::PanelState> {
        self.read_state_at(VcpPriority::Sampler).await
    }

    /// Read the active input source at sampler priority (VCP `0x60`).
    ///
    /// Unlike [`Self::read_state_sampled`], this preserves read failures and
    /// lock skips so coordination and doctor consumers can distinguish an
    /// unreadable panel from a skipped sample.
    ///
    /// # Errors
    ///
    /// Returns an error if the controller has been probed but its VCP read
    /// fails, including [`INPUT_SOURCE_SKIPPED`] when sampler priority yields
    /// to a command-path caller, or if the reply cannot fit in an input code.
    async fn read_input_source_sampled(&self) -> Result<Option<u8>, String> {
        let (ident, lock) = {
            let state = self.state.lock().unwrap();
            match (&state.matched_ident, &state.panel_lock) {
                (Some(id), Some(lock)) => (id.clone(), Arc::clone(lock)),
                _ => return Ok(None),
            }
        };

        match self
            .ops
            .get_vcp_raw(&ident, VCP_INPUT_SOURCE, &lock, VcpPriority::Sampler)
            .await
        {
            Ok(raw) => decode_input_source(raw).map(Some),
            Err(error) if error == VCP_SKIPPED => Err(INPUT_SOURCE_SKIPPED.to_string()),
            Err(error) => Err(error),
        }
    }

    /// Read the active input source at command priority (VCP `0x60`).
    async fn read_input_source(&self) -> Result<Option<u8>, String> {
        let (ident, lock) = {
            let state = self.state.lock().unwrap();
            match (&state.matched_ident, &state.panel_lock) {
                (Some(id), Some(lock)) => (id.clone(), Arc::clone(lock)),
                _ => return Ok(None),
            }
        };

        self.ops
            .get_vcp_raw(&ident, VCP_INPUT_SOURCE, &lock, VcpPriority::Command)
            .await
            .and_then(|raw| decode_input_source(raw).map(Some))
    }

    fn last_power_on(&self) -> Option<tokio::time::Instant> {
        self.state.lock().unwrap().last_power_on
    }

    async fn ensure_powered_on(&self) -> Result<bool, String> {
        let (ident, lock) = {
            let state = self.state.lock().unwrap();
            if !state.d6_supported {
                return Ok(false);
            }
            match (&state.matched_ident, &state.panel_lock) {
                (Some(id), Some(lock)) => (id.clone(), Arc::clone(lock)),
                _ => return Ok(false),
            }
        };
        let current = self
            .ops
            .get_vcp(&ident, VCP_POWER, &lock, VcpPriority::Command)
            .await?;
        if current == D6_ON {
            return Ok(false);
        }
        self.ops
            .set_vcp(&ident, VCP_POWER, D6_ON, &lock, VcpPriority::Command)
            .await?;
        self.state.lock().unwrap().last_power_on = Some(tokio::time::Instant::now());
        Ok(true)
    }

    /// Select the active input source with VCP `0x60` at command priority.
    ///
    /// `CoreDisplay` can report an acknowledged I²C write that the panel ignores. Success is
    /// therefore conditional on an immediate command-priority readback of the requested value.
    /// The readback is retried up to `VERIFY_READBACK_MAX_ATTEMPTS` times with an
    /// escalating `VERIFY_READBACK_RETRY_DELAYS` schedule because the DDC bus on shared
    /// panels garbles the verification read despite the write having succeeded (issue #138) —
    /// and after an input switch the panel keeps answering with checksum-mismatch garble for
    /// the whole re-sync window (observed live on the AOC AG326UZD: a successful switch
    /// reported `E_DISPLAY_IO` because three 200ms-spaced reads all landed inside re-sync).
    /// The schedule spans ~3.5s so the final attempts land after the panel has settled on
    /// the new input. A clean read carrying the wrong value is a genuine failure and returns
    /// immediately — only transport-level errors are retried, so a silently-ignored write is
    /// still detected.
    async fn write_input_source(&self, target: InputSourceTarget) -> Result<(), CmdFailure> {
        // Escalating retry schedule for the verification readback (issue #138): the
        // early attempts catch plain bus-contention garble cheaply; the late ones
        // outlast the panel's input re-sync window.
        const VERIFY_READBACK_RETRY_DELAYS: [Duration; 4] = [
            Duration::from_millis(200),
            Duration::from_millis(500),
            Duration::from_secs(1),
            Duration::from_millis(1800),
        ];
        #[allow(clippy::cast_possible_truncation)] // 4-element const array
        const VERIFY_READBACK_MAX_ATTEMPTS: u32 = VERIFY_READBACK_RETRY_DELAYS.len() as u32 + 1;

        let (ident, lock) = self.ensure_probed().await?;
        let ident = ident.to_string();

        self.ops
            .set_vcp(
                &ident,
                VCP_INPUT_SOURCE,
                u16::from(target.write_code),
                &lock,
                VcpPriority::Command,
            )
            .await
            .map_err(|error| CmdFailure {
                controller: Self::NAME.to_string(),
                error: format!("{E_DISPLAY_IO}: failed to set input source: {error}"),
            })?;

        // Verification readback with retry — transport-level read failures
        // (bus noise, concurrent DDC traffic) are retried; a semantic mismatch
        // (clean read but wrong value) fails immediately without retry.
        let mut last_error: Option<String> = None;
        for attempt in 0..VERIFY_READBACK_MAX_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(VERIFY_READBACK_RETRY_DELAYS[(attempt - 1) as usize]).await;
            }
            match self
                .ops
                .get_vcp(&ident, VCP_INPUT_SOURCE, &lock, VcpPriority::Command)
                .await
            {
                Ok(readback) => {
                    let (verified, expected) = match target.expected_readback {
                        InputSourceReadback::Exact(expected) => (
                            readback == u16::from(expected),
                            format!("Exact(0x{expected:02x})"),
                        ),
                        InputSourceReadback::DifferentFrom(local) => (
                            readback != u16::from(local),
                            format!("DifferentFrom(0x{local:02x})"),
                        ),
                    };
                    if !verified {
                        // Clean read but wrong semantic value — genuine failure, no retry.
                        return Err(CmdFailure {
                            controller: Self::NAME.to_string(),
                            error: format!(
                                "{E_DISPLAY_IO}: input-source write verification mismatch on {ident}: wrote 0x{write_code:02x}, expected {expected}, observed 0x{readback:02x}",
                                write_code = target.write_code,
                            ),
                        });
                    }
                    return Ok(());
                }
                Err(error) => {
                    // Cache the last error for the final failure message.
                    last_error = Some(error);
                }
            }
        }

        // All verification read attempts failed.
        let error = last_error.unwrap_or_else(|| "unknown".to_string());
        Err(CmdFailure {
            controller: Self::NAME.to_string(),
            error: format!(
                "{E_DISPLAY_IO}: input-source write verification read failed on {ident} after {VERIFY_READBACK_MAX_ATTEMPTS} attempts: {error}"
            ),
        })
    }

    /// Read the panel's cumulative usage-hours counter (VCP `0xC0`,
    /// MCCS "Display Usage Time").
    ///
    /// Command priority: usage-hours is read once, at ledger-creation
    /// (seeding) time — an operator- or daemon-startup-triggered
    /// command-path event, per the `ddc_lock` module's command/sampler
    /// classification, never a periodic sample.
    ///
    /// Returns `None` when the controller has not been probed, when the
    /// display doesn't support VCP `0xC0`, or on any read failure — the
    /// honest "couldn't seed" answer; the caller (wear-ledger seeding,
    /// task T7) falls back to an unseeded ledger rather than fabricating a
    /// value.
    async fn read_usage_hours(&self) -> Option<u32> {
        let (ident, lock) = {
            let state = self.state.lock().unwrap();
            match (&state.matched_ident, &state.panel_lock) {
                (Some(id), Some(lock)) => (id.clone(), Arc::clone(lock)),
                _ => return None,
            }
        };
        let raw = self
            .ops
            .get_vcp_raw(&ident, VCP_USAGE_HOURS, &lock, VcpPriority::Command)
            .await
            .ok()?;
        Some(decode_usage_hours(raw))
    }

    /// The bus-derived panel I/O lock key. `None` before probe.
    fn panel_identity(&self) -> Option<String> {
        self.state.lock().unwrap().matched_ident.clone()
    }

    fn wear_identity(&self) -> Option<String> {
        let state = self.state.lock().unwrap();
        state
            .claim_identity
            .as_ref()
            .filter(|identity| identity.split(':').count() == 3)
            .cloned()
            .or_else(|| state.matched_ident.clone())
    }

    /// Cross-machine claim identity (spec F5): the EDID-derived
    /// `manufacturer:model[:serial]` resolved during `probe`, independent of
    /// the bus-prefixed `panel_identity`. `None` before `probe()` or when the
    /// panel exposed no EDID manufacturer/model — the honest answer that makes
    /// the claim broadcast answer `Denied(identity_unavailable)` rather than
    /// match on a fabricated key.
    fn claim_identity(&self) -> Option<String> {
        self.state.lock().unwrap().claim_identity.clone()
    }
}

impl DdcciController {
    fn wake_verification(&self, ident: Arc<str>, lock: Arc<PanelLock>) -> WakeVerification {
        let ops = Arc::clone(&self.ops);
        Box::pin(async move {
            match ops
                .get_vcp(&ident, VCP_POWER, &lock, VcpPriority::Sampler)
                .await
            {
                Ok(D6_ON) => false,
                Ok(value) => {
                    tracing::warn!(event = "ddc_wake_unverified", display = %ident, observed_d6 = value);
                    true
                }
                Err(error) => {
                    tracing::debug!(event = "ddc_wake_verify_read_failed", display = %ident, %error);
                    false
                }
            }
        })
    }

    /// Verify a `PowerOff` write without treating a panel that stops answering
    /// during its sleep transition as a failed blank. Any MCCS off state
    /// ([`D6_OFF_STATES`]) confirms the write. A readback that still reports
    /// the on value is actionable evidence that the write was `ACKed` but not
    /// applied, and a value outside the MCCS range is no evidence of off;
    /// both fail and let the executor try the next controller.
    async fn verify_power_off_write(
        &self,
        ident: &str,
        lock: &Arc<PanelLock>,
    ) -> Result<(), CmdFailure> {
        match self
            .ops
            .get_vcp(ident, VCP_POWER, lock, VcpPriority::Command)
            .await
        {
            Ok(v) if D6_OFF_STATES.contains(&v) => Ok(()),
            Ok(v) => Err(CmdFailure {
                controller: Self::NAME.to_string(),
                error: format!(
                    "{E_DISPLAY_IO}: failed to verify power-off write on {ident}: \
                     post-write verification mismatch: wrote {D6_OFF}, read back {v}"
                ),
            }),
            Err(e) => {
                tracing::warn!(
                    event = "ddcci_power_off_readback_unavailable",
                    display = %ident,
                    error = %e,
                    "D6 power-off readback unavailable after write; accepting sleep transition",
                );
                Ok(())
            }
        }
    }

    /// Post-write verification for a `BrightnessZero` blank's
    /// `set_vcp(0x10, 0)` write, plus the rollback invariant (Task 6): a
    /// DDC write can silently fail to land (flaky I²C bus, loose cable,
    /// a monitor that ACKs but ignores the command) — reading it back
    /// immediately after is the only way to know before the caller trusts
    /// the panel is actually dark.
    ///
    /// On verification failure (the readback errors, or succeeds but
    /// disagrees with the just-written `0`) this makes exactly ONE
    /// best-effort attempt to write the panel back to its saved operator
    /// level — first-blank-wins: the EXISTING `saved_brightness` if an
    /// earlier blank in this session already established one, else
    /// `pre_write` (this blank's own pre-write reading, the value that
    /// would have become `saved_brightness` had verification succeeded) —
    /// before returning the ORIGINAL verification error. A rollback
    /// failure is appended to that error's detail, never swallowed and
    /// never substituted for the original error. This is a single
    /// same-transaction attempt, not a loop: retry policy belongs to the
    /// executor above this controller (`crate::executor::DisplayExecutor`),
    /// which already treats one `blank()` call as one attempt.
    async fn verify_brightness_zero_write(
        &self,
        ident: &str,
        lock: &Arc<PanelLock>,
        pre_write: u16,
    ) -> Result<(), CmdFailure> {
        let verify_err = match self
            .ops
            .get_vcp(ident, VCP_BRIGHTNESS, lock, VcpPriority::Command)
            .await
        {
            Ok(0) => return Ok(()),
            Ok(v) => format!("post-write verification mismatch: wrote 0, read back {v}"),
            Err(e) => format!("post-write verification read failed: {e}"),
        };

        let rollback_value = {
            let state = self.state.lock().unwrap();
            state.saved_brightness.unwrap_or(pre_write)
        };

        let mut detail = format!(
            "{E_DISPLAY_IO}: failed to verify brightness-zero write on {ident}: {verify_err}"
        );
        if let Err(rollback_e) = self
            .ops
            .set_vcp(
                ident,
                VCP_BRIGHTNESS,
                rollback_value,
                lock,
                VcpPriority::Command,
            )
            .await
        {
            use std::fmt::Write;
            let _ = write!(
                detail,
                " (rollback to saved brightness {rollback_value} also failed: {rollback_e})"
            );
        }
        Err(CmdFailure {
            controller: Self::NAME.to_string(),
            error: detail,
        })
    }

    /// Shared implementation of [`DisplayController::read_state`] and
    /// [`DisplayController::read_state_sampled`] — identical decode logic,
    /// differing only in the panel-lock acquisition strategy `prio`
    /// selects. Keeping one implementation means the two trait methods can
    /// never drift apart on what "brightness" or "power" means.
    async fn read_state_at(&self, prio: VcpPriority) -> Option<dormant_core::traits::PanelState> {
        use dormant_core::traits::{PanelState, PowerState};

        let (ident, lock, d6_supported) = {
            let state = self.state.lock().unwrap();
            match (&state.matched_ident, &state.panel_lock) {
                (Some(id), Some(lock)) => (id.clone(), Arc::clone(lock), state.d6_supported),
                _ => return None,
            }
        };

        // Brightness: 0x10 is continuous 0–100 on every DDC/CI monitor.
        let brightness = self
            .ops
            .get_vcp(&ident, VCP_BRIGHTNESS, &lock, prio)
            .await
            .ok();

        // Power: 0xD6 only exists on displays that advertised D6 support
        // during probe. Skip the read entirely on a non-D6 panel — an
        // unsupported-code read every 2s coordination tick is wasted bus
        // traffic under the panel lock, and a misclassified error reply
        // would needlessly invalidate the handle cache (issue #127).
        //
        // Map the VCP value to `PowerState`:
        // - 0x01 → On
        // - any other readable value → Standby (0x02 standby, 0x03 suspend,
        //   0x04 off-soft, 0x05 off-hard — all "panel not in use" family)
        // - read error / unsupported (including a sampler-priority skip) →
        //   None
        let power = if d6_supported {
            match self.ops.get_vcp(&ident, VCP_POWER, &lock, prio).await {
                Ok(D6_ON) => Some(PowerState::On),
                Ok(_) => Some(PowerState::Standby),
                Err(_) => None,
            }
        } else {
            None
        };

        // Return Some only when at least one read succeeded; an empty
        // PanelState would defeat the exercise's "did anything change?"
        // comparison.
        if brightness.is_none() && power.is_none() {
            None
        } else {
            Some(PanelState { power, brightness })
        }
    }
}

/// Decode a VCP `0xC0` raw reply `[mh, ml, sh, sl]` into a usage-hours
/// count.
///
/// `mh` (max-high) is unused by this feature's MCCS encoding. `ml`
/// (max-low) carries the high-order byte of a value that can exceed 16
/// bits — this is why usage-hours is read via
/// [`crate::vcp_ops::VcpOps::get_vcp_raw`] rather than the plain `get_vcp`
/// `u16` path, which cannot represent more than 65535.
fn decode_usage_hours(raw: [u8; 4]) -> u32 {
    let [_mh, ml, sh, sl] = raw;
    (u32::from(ml) << 16) | (u32::from(sh) << 8) | u32::from(sl)
}

/// Decode a VCP `0x60` raw reply `[mh, ml, sh, sl]` into an input-source code.
///
/// The maximum bytes are intentionally opaque: some panels report source codes
/// outside their advertised capability map. Input-source codes must fit in the
/// low byte, so a non-zero current-value high byte is rejected.
fn decode_input_source(raw: [u8; 4]) -> Result<u8, String> {
    let [_mh, _ml, sh, sl] = raw;
    if sh == 0 {
        Ok(sl)
    } else {
        Err(format!("input source value exceeds u8: 0x{sh:02X}{sl:02X}"))
    }
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[allow(clippy::uninlined_format_args)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::executor::{DisplayExecutor, RetrySettings};
    use crate::vcp_ops::FakeVcp;
    use crate::vcp_ops::VcpDisplayInfo;
    use dormant_core::traits::CommandSink;
    use dormant_core::types::DisplayId;

    /// Helper: build a `FakeVcp` with one display.
    fn single_display_vcp() -> FakeVcp {
        FakeVcp::new(vec![VcpDisplayInfo {
            ident_string: "i2c-dev:56 DEL DELL U2723QE".into(),
            manufacturer: None,
            model: None,
            serial: None,
        }])
    }

    const VERIFY_PANEL: &str = "i2c-dev:56 DEL DELL U2723QE";

    async fn wait_for_verification(executor: &DisplayExecutor) {
        tokio::time::timeout(Duration::from_secs(10), executor.take_verification_task())
            .await
            .unwrap()
            .unwrap();
    }

    async fn wake_verification_fixture() -> (Arc<FakeVcp>, DisplayExecutor) {
        let fake = Arc::new(single_display_vcp());
        fake.expect_get(VERIFY_PANEL, VCP_POWER, Ok(D6_ON));
        let controller = DdcciController::with_ops(
            None,
            80,
            BlankMode::PowerOff,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        let mut executor = DisplayExecutor::new(
            DisplayId("panel".into()),
            vec![Box::new(controller)],
            BlankMode::PowerOff,
            RetrySettings {
                wake_retries: 0,
                wake_retry_backoff: Duration::ZERO,
            },
        );
        for (_, result) in executor.probe_all().await {
            result.unwrap();
        }
        let _ = fake.take_call_log();
        (fake, executor)
    }

    #[tokio::test(start_paused = true)]
    async fn wake_verification_retries_unapplied_ack_exactly_once_off_path() {
        let (fake, executor) = wake_verification_fixture().await;
        fake.expect_set(VERIFY_PANEL, VCP_POWER, D6_ON, Ok(()));
        fake.expect_get(VERIFY_PANEL, VCP_POWER, Ok(D6_OFF));
        fake.expect_set(VERIFY_PANEL, VCP_POWER, D6_ON, Ok(()));
        fake.expect_get(VERIFY_PANEL, VCP_POWER, Ok(D6_OFF));

        executor.wake().await.unwrap();
        assert_eq!(
            fake.take_call_log(),
            [format!("set_vcp({VERIFY_PANEL}, 0xD6, 1)")],
            "the wake call must return after one D6 write",
        );
        wait_for_verification(&executor).await;
        assert_eq!(
            fake.take_call_log(),
            [
                format!("get_vcp({VERIFY_PANEL}, 0xD6)"),
                format!("set_vcp({VERIFY_PANEL}, 0xD6, 1)")
            ],
            "an unapplied ACK must produce one delayed D6 read and one executor re-wake",
        );
    }

    #[tokio::test(start_paused = true)]
    async fn wake_verification_reads_applied_wake_without_retry() {
        let (fake, executor) = wake_verification_fixture().await;
        fake.expect_set(VERIFY_PANEL, VCP_POWER, D6_ON, Ok(()));
        fake.expect_get(VERIFY_PANEL, VCP_POWER, Ok(D6_ON));
        executor.wake().await.unwrap();
        let _ = fake.take_call_log();

        wait_for_verification(&executor).await;
        assert_eq!(
            fake.take_call_log(),
            [format!("get_vcp({VERIFY_PANEL}, 0xD6)")],
            "an applied wake must be read once without a re-wake",
        );
    }

    #[tokio::test(start_paused = true)]
    async fn wake_verification_does_not_retry_a_read_error() {
        let (fake, executor) = wake_verification_fixture().await;
        fake.expect_set(VERIFY_PANEL, VCP_POWER, D6_ON, Ok(()));
        fake.expect_get(VERIFY_PANEL, VCP_POWER, Err("read failed".into()));
        executor.wake().await.unwrap();
        let _ = fake.take_call_log();

        wait_for_verification(&executor).await;
        assert_eq!(
            fake.take_call_log(),
            [format!("get_vcp({VERIFY_PANEL}, 0xD6)")],
            "an unreadable wake must be read once without a re-wake",
        );
    }

    #[tokio::test(start_paused = true)]
    async fn wake_verification_blank_cancels_only_the_pending_wake() {
        let (fake, executor) = wake_verification_fixture().await;
        fake.expect_set(VERIFY_PANEL, VCP_POWER, D6_ON, Ok(()));
        fake.expect_set(VERIFY_PANEL, VCP_POWER, D6_OFF, Ok(()));
        fake.expect_get(VERIFY_PANEL, VCP_POWER, Ok(D6_OFF));
        executor.wake().await.unwrap();
        executor.blank(BlankMode::PowerOff).await.unwrap();
        let _ = fake.take_call_log();

        wait_for_verification(&executor).await;
        assert!(
            fake.take_call_log().is_empty(),
            "the blank must cancel the pending D6 check"
        );

        fake.expect_set(VERIFY_PANEL, VCP_POWER, D6_ON, Ok(()));
        fake.expect_get(VERIFY_PANEL, VCP_POWER, Ok(D6_ON));
        executor.wake().await.unwrap();
        let _ = fake.take_call_log();
        wait_for_verification(&executor).await;
        assert_eq!(
            fake.take_call_log(),
            [format!("get_vcp({VERIFY_PANEL}, 0xD6)")],
            "a request after the blank must still get its own D6 check",
        );
    }

    #[tokio::test(start_paused = true)]
    async fn wake_verification_shutdown_cancels_pending_check() {
        let (fake, executor) = wake_verification_fixture().await;
        let shutdown = tokio_util::sync::CancellationToken::new();
        let executor = executor.with_wake_verification(Duration::from_secs(2), &shutdown);
        fake.expect_set(VERIFY_PANEL, VCP_POWER, D6_ON, Ok(()));
        fake.expect_get(VERIFY_PANEL, VCP_POWER, Ok(D6_OFF));
        executor.wake().await.unwrap();
        let _ = fake.take_call_log();
        shutdown.cancel();

        wait_for_verification(&executor).await;
        assert!(
            fake.take_call_log().is_empty(),
            "shutdown must cancel the pending D6 check"
        );
    }

    /// Helper: build a `FakeVcp` with two displays.
    fn two_display_vcp() -> FakeVcp {
        FakeVcp::new(vec![
            VcpDisplayInfo {
                ident_string: "i2c-dev:56 DEL DELL U2723QE".into(),
                manufacturer: None,
                model: None,
                serial: None,
            },
            VcpDisplayInfo {
                ident_string: "i2c-dev:57 SAM SAMSUNG".into(),
                manufacturer: None,
                model: None,
                serial: None,
            },
        ])
    }

    // ── probe tests ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn probe_single_display_auto_match() {
        let fake = Arc::new(single_display_vcp());
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::PowerOff,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();

        let state = ctrl.state.lock().unwrap();
        assert_eq!(
            state.matched_ident.as_deref(),
            Some("i2c-dev:56 DEL DELL U2723QE")
        );
    }

    #[tokio::test]
    async fn probe_matcher_substring() {
        let fake = Arc::new(two_display_vcp());
        let mut ctrl = DdcciController::with_ops(
            Some("DELL".into()),
            80,
            BlankMode::PowerOff,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();

        let state = ctrl.state.lock().unwrap();
        assert_eq!(
            state.matched_ident.as_deref(),
            Some("i2c-dev:56 DEL DELL U2723QE")
        );
    }

    #[tokio::test]
    async fn probe_no_match_errs() {
        let fake = Arc::new(single_display_vcp());
        let mut ctrl = DdcciController::with_ops(
            Some("NONEXISTENT".into()),
            80,
            BlankMode::PowerOff,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        let err = ctrl.probe().await.unwrap_err();
        assert!(
            err.to_string().contains("no DDC/CI display matches"),
            "error should mention no match: {err}"
        );
    }

    #[tokio::test]
    async fn probe_multiple_without_matcher_errs() {
        let fake = Arc::new(two_display_vcp());
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::PowerOff,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        let err = ctrl.probe().await.unwrap_err();
        assert!(
            err.to_string().contains("set ddc_display"),
            "error should tell user to set ddc_display: {err}"
        );
    }

    #[tokio::test]
    async fn probe_detects_d6() {
        // D6 supported
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Ok(D6_ON));
            f
        });
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::PowerOff,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();
        {
            let state = ctrl.state.lock().unwrap();
            assert!(state.d6_supported, "D6 should be supported");
        }
        assert!(
            ctrl.supported_modes().contains(&BlankMode::PowerOff),
            "PowerOff should be in supported_modes when D6 is supported"
        );

        // D6 not supported
        let fake2 = Arc::new({
            let f = single_display_vcp();
            f.expect_get(
                "i2c-dev:56 DEL DELL U2723QE",
                VCP_POWER,
                Err("unsupported".into()),
            );
            f
        });
        let mut ctrl2 = DdcciController::with_ops(
            None,
            80,
            BlankMode::PowerOff,
            Arc::clone(&fake2) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl2.probe().await.unwrap();
        {
            let state = ctrl2.state.lock().unwrap();
            assert!(!state.d6_supported, "D6 should NOT be supported");
        }
        assert!(
            !ctrl2.supported_modes().contains(&BlankMode::PowerOff),
            "PowerOff should NOT be in supported_modes when D6 is unsupported"
        );
    }

    /// #123: a single transient VCP read failure (e.g. bus contention from
    /// a concurrent coordination poll) should not permanently drop `PowerOff`
    /// from `supported_modes()`. The probe retries D6 detection up to 3×
    /// with 50 ms backoff.
    #[tokio::test]
    async fn probe_detects_d6_after_transient_failure() {
        let ident = "i2c-dev:56 DEL DELL U2723QE";
        // First call: transient failure (bus contention).
        // Second call: succeeds (bus clear).
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get(ident, VCP_POWER, Err("DDC/CI read failure".into()));
            f.expect_get(ident, VCP_POWER, Ok(D6_ON));
            f
        });
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::PowerOff,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();
        {
            let state = ctrl.state.lock().unwrap();
            assert!(
                state.d6_supported,
                "D6 should be detected after retry on transient failure"
            );
        }
        assert!(
            ctrl.supported_modes().contains(&BlankMode::PowerOff),
            "PowerOff should be in supported_modes after retry"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn d6_probe_waits_only_between_failed_reads() {
        let ident = "i2c-dev:56 DEL DELL U2723QE";
        let fake = Arc::new(single_display_vcp());
        for _ in 0..3 {
            fake.expect_get(ident, VCP_POWER, Err("unsupported".into()));
        }
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::PowerOff,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );

        let start = tokio::time::Instant::now();
        ctrl.probe().await.unwrap();

        let elapsed = start.elapsed();
        assert!(
            (Duration::from_millis(100)..=Duration::from_millis(105)).contains(&elapsed),
            "D6 probe must wait twice, not after the last failure; got {elapsed:?}"
        );
        assert!(!ctrl.supported_modes().contains(&BlankMode::PowerOff));
    }

    /// `read_state_at` skips the VCP 0xD6 read when `probe()` recorded
    /// `d6_supported = false`. A non-D6 panel returns an unsupported-code
    /// error on every D6 read; without the skip, each 2s coordination tick
    /// would issue a wasted bus transaction under the panel lock (and risk a
    /// misclassified error invalidating the handle cache — issue #127). The
    /// skip is stable across ticks.
    #[tokio::test]
    async fn read_state_at_skips_d6_when_unsupported() {
        let ident = "i2c-dev:56 DEL DELL U2723QE";
        let fake = Arc::new({
            let f = single_display_vcp();
            // probe: D6 read errors → d6_supported = false.
            f.expect_get(ident, VCP_POWER, Err("DDC/CI error: unsupported".into()));
            f
        });
        let locks = PanelLocks::new();
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &locks,
        );
        ctrl.probe().await.unwrap();
        assert!(
            !ctrl.state.lock().unwrap().d6_supported,
            "probe must record d6_supported = false when the D6 read errors"
        );
        // Drop the probe's call log so only the tick reads remain.
        let _ = fake.take_call_log();

        // A coordination tick reads input source (0x60) then panel state
        // (brightness 0x10 + power 0xD6). On a non-D6 panel the 0xD6 read is
        // skipped — only 0x60 and 0x10 hit the bus.
        fake.expect_get_raw(ident, VCP_INPUT_SOURCE, Ok([0xFF, 0xFF, 0x00, 0x11]));
        fake.expect_get(ident, VCP_BRIGHTNESS, Ok(42));

        assert_eq!(ctrl.read_input_source_sampled().await, Ok(Some(0x11)));
        let state = ctrl
            .read_state_sampled()
            .await
            .expect("brightness read succeeds → Some(PanelState)");
        assert_eq!(state.brightness, Some(42));
        assert!(state.power.is_none(), "non-D6 panel: power must be None");

        let log = fake.take_call_log();
        assert!(
            !log.iter().any(|c| c.contains("0xD6")),
            "non-D6 panel: 0xD6 must never be read: {log:?}"
        );
        assert_eq!(
            log,
            vec![
                format!("get_vcp_raw({ident}, 0x{VCP_INPUT_SOURCE:02X})"),
                format!("get_vcp({ident}, 0x{VCP_BRIGHTNESS:02X})"),
            ]
        );

        // Tick 2: D6 still skipped — the skip is stable, not one-shot.
        fake.expect_get_raw(ident, VCP_INPUT_SOURCE, Ok([0xFF, 0xFF, 0x00, 0x12]));
        fake.expect_get(ident, VCP_BRIGHTNESS, Ok(43));
        let _ = ctrl.read_input_source_sampled().await;
        let _ = ctrl.read_state_sampled().await;
        let log2 = fake.take_call_log();
        assert!(
            !log2.iter().any(|c| c.contains("0xD6")),
            "tick 2: 0xD6 must still be skipped: {log2:?}"
        );
    }

    // ── F5: claim_identity retention through probe ─────────────────────────

    /// F5: `DdcciController::probe` retains the EDID-derived `claim_identity`
    /// from the matched display's [`VcpDisplayInfo`], exposed via the
    /// [`DisplayController::claim_identity`] trait method — independent of
    /// the bus-prefixed `panel_identity` (which stays the `ident_string`).
    #[tokio::test]
    async fn probe_retains_claim_identity_from_matched_display() {
        let fake = Arc::new(FakeVcp::new(vec![VcpDisplayInfo::for_test(
            "i2c-dev:56 DEL DELL U2723QE",
            "DEL",
            "U2723QE",
            Some("SN-42"),
        )]));
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::PowerOff,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();
        assert_eq!(
            ctrl.claim_identity().as_deref(),
            Some("DEL:U2723QE:SN-42"),
            "probe must retain the EDID-derived claim identity"
        );
        // panel_identity stays the bus-prefixed ident_string (unchanged).
        assert_eq!(
            ctrl.panel_identity().as_deref(),
            Some("i2c-dev:56 DEL DELL U2723QE"),
        );
    }

    // ── blank tests ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn blank_brightness_saves_then_zeroes() {
        let fake = Arc::new({
            let f = single_display_vcp();
            // probe: D6 not supported
            f.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Err("no".into()));
            f
        });
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();

        // Now blank with BrightnessZero — needs get(0x10) then set(0x10, 0)
        // then a post-write verification get(0x10) confirming it landed.
        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, Ok(75));
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, 0, Ok(()));
        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, Ok(0));

        ctrl.blank(BlankMode::BrightnessZero).await.unwrap();

        let state = ctrl.state.lock().unwrap();
        assert_eq!(state.saved_brightness, Some(75));
        // last_blank_mode must be recorded on success so `wake()` can pick
        // the brightness-restore path.
        assert_eq!(state.last_blank_mode, Some(BlankMode::BrightnessZero));

        let log = fake.take_call_log();
        assert!(
            log.iter()
                .any(|l| l.contains("get_vcp") && l.contains("0x10")),
            "should have read brightness before setting: {log:?}"
        );
        assert!(
            log.iter()
                .any(|l| l.contains("set_vcp") && l.contains("0x10") && l.contains('0')),
            "should have set brightness to 0: {log:?}"
        );
    }

    /// Must 1 regression: a second blank while already blanked must NOT
    /// overwrite `saved_brightness` with the current (zero) value.
    #[tokio::test]
    async fn blank_twice_does_not_overwrite_saved_brightness() {
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Err("no".into()));
            f
        });
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();

        // First blank at 75 → saves 75, sets to 0.
        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, Ok(75));
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, 0, Ok(()));
        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, Ok(0));
        ctrl.blank(BlankMode::BrightnessZero).await.unwrap();
        assert_eq!(
            ctrl.state.lock().unwrap().saved_brightness,
            Some(75),
            "first blank should save 75"
        );

        // Second blank reads current=0, sets to 0 again — must NOT clobber.
        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, Ok(0));
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, 0, Ok(()));
        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, Ok(0));
        ctrl.blank(BlankMode::BrightnessZero).await.unwrap();
        assert_eq!(
            ctrl.state.lock().unwrap().saved_brightness,
            Some(75),
            "second blank must NOT overwrite saved_brightness with 0"
        );

        // Wake restores 75, not 0.
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, 75, Ok(()));
        ctrl.wake().await.unwrap();
    }

    #[tokio::test]
    async fn wake_restores_saved_brightness() {
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Err("no".into()));
            f
        });
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();

        // Blank to save brightness
        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, Ok(42));
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, 0, Ok(()));
        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, Ok(0));
        ctrl.blank(BlankMode::BrightnessZero).await.unwrap();

        // Wake — should restore saved 42
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, 42, Ok(()));
        ctrl.wake().await.unwrap();

        let log = fake.take_call_log();
        assert!(
            log.iter()
                .any(|l| l.contains("set_vcp") && l.contains("0x10") && l.contains("42")),
            "should restore saved brightness 42: {log:?}"
        );
    }

    /// Must 2: wake clears `saved_brightness` so the next blank re-saves fresh.
    #[tokio::test]
    async fn wake_clears_saved_for_next_cycle() {
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Err("no".into()));
            f
        });
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();

        // First blank at 75.
        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, Ok(75));
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, 0, Ok(()));
        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, Ok(0));
        ctrl.blank(BlankMode::BrightnessZero).await.unwrap();
        assert_eq!(ctrl.state.lock().unwrap().saved_brightness, Some(75));

        // Wake clears saved.
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, 75, Ok(()));
        ctrl.wake().await.unwrap();
        assert!(
            ctrl.state.lock().unwrap().saved_brightness.is_none(),
            "wake should clear saved_brightness"
        );

        // Second blank at 90 → re-saves 90 (not stale 75).
        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, Ok(90));
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, 0, Ok(()));
        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, Ok(0));
        ctrl.blank(BlankMode::BrightnessZero).await.unwrap();
        assert_eq!(
            ctrl.state.lock().unwrap().saved_brightness,
            Some(90),
            "second blank should re-save fresh brightness 90"
        );
    }

    /// RED regression for #33: a mode switch between two `BrightnessZero`
    /// blanks must not leak stale `saved_brightness` across the
    /// intervening successful non-brightness blank. Sequence:
    /// `BrightnessZero` at 75 -> successful `PowerOff` -> `BrightnessZero`
    /// at 60 -> wake. Wake must restore the FRESH 60 (saved by the second
    /// brightness-zero blank), not the stale 75 saved before the mode
    /// switch.
    #[tokio::test]
    async fn mode_switch_clears_stale_saved_brightness() {
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Ok(D6_ON));
            f
        });
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();

        // First BrightnessZero blank at 75 -> saves 75.
        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, Ok(75));
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, 0, Ok(()));
        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, Ok(0));
        ctrl.blank(BlankMode::BrightnessZero).await.unwrap();
        assert_eq!(ctrl.state.lock().unwrap().saved_brightness, Some(75));

        // Mode switch: a successful PowerOff blank must clear the stale
        // saved_brightness.
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, D6_OFF, Ok(()));
        ctrl.blank(BlankMode::PowerOff).await.unwrap();
        assert_eq!(
            ctrl.state.lock().unwrap().saved_brightness,
            None,
            "a successful non-brightness blank must clear stale saved_brightness"
        );

        // Second BrightnessZero blank at 60 -- must re-save fresh (60),
        // not skip saving because a stale saved_brightness was still Some.
        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, Ok(60));
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, 0, Ok(()));
        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, Ok(0));
        ctrl.blank(BlankMode::BrightnessZero).await.unwrap();
        assert_eq!(ctrl.state.lock().unwrap().saved_brightness, Some(60));

        // Wake -- must restore 60, not stale 75. Only 60 is scripted: if
        // the fake observes a set_vcp(0x10, 75) call instead, wake()
        // surfaces that as a CmdFailure and this unwrap panics.
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, D6_ON, Ok(()));
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, 60, Ok(()));
        ctrl.wake().await.unwrap();

        let log = fake.take_call_log();
        assert!(
            log.iter()
                .any(|l| l.contains("set_vcp") && l.contains("0x10") && l.contains("60")),
            "wake should restore fresh 60, not stale 75: {log:?}"
        );
    }

    /// Failure sibling of `mode_switch_clears_stale_saved_brightness`: if
    /// the intervening non-brightness blank FAILS (D6 write error), the
    /// prior successful brightness-zero save must survive -- it may still
    /// describe the physical panel and remains the safest wake fallback.
    #[tokio::test]
    async fn failed_mode_switch_preserves_saved_brightness() {
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Ok(D6_ON));
            f
        });
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();

        // BrightnessZero blank at 75 -> saves 75.
        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, Ok(75));
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, 0, Ok(()));
        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, Ok(0));
        ctrl.blank(BlankMode::BrightnessZero).await.unwrap();
        assert_eq!(ctrl.state.lock().unwrap().saved_brightness, Some(75));

        // Failed PowerOff blank -- the D6-off write itself errors.
        fake.expect_set(
            "i2c-dev:56 DEL DELL U2723QE",
            VCP_POWER,
            D6_OFF,
            Err("write failed".into()),
        );
        let err = ctrl.blank(BlankMode::PowerOff).await.unwrap_err();
        assert!(
            err.error.contains("failed to set power off"),
            "blank failure should mention power-off write: {err}"
        );

        // saved_brightness (and last_blank_mode) must survive the failed
        // blank -- a failed D6 write must NOT clear the safest fallback.
        assert_eq!(
            ctrl.state.lock().unwrap().saved_brightness,
            Some(75),
            "a failed non-brightness blank must NOT clear saved_brightness"
        );
        assert_eq!(
            ctrl.state.lock().unwrap().last_blank_mode,
            Some(BlankMode::BrightnessZero),
            "a failed blank must not overwrite last_blank_mode"
        );

        // Wake still restores 75.
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, D6_ON, Ok(()));
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, 75, Ok(()));
        ctrl.wake().await.unwrap();
    }

    /// After a daemon restart the saved brightness is gone (in-memory
    /// state is lost). For a `BrightnessZero`-primary display, the wake
    /// path must still bring the panel to the operator-tuned
    /// `restore_brightness` config default (restart-safety-net).
    #[tokio::test]
    async fn wake_without_saved_uses_config_default() {
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Err("no".into()));
            f
        });
        let mut ctrl = DdcciController::with_ops(
            None,
            55,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();

        // Wake without any blank first — last_blank_mode is None, primary
        // is BrightnessZero, saved_brightness is None → fall through to
        // restore_brightness (55).
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, 55, Ok(()));
        ctrl.wake().await.unwrap();

        let log = fake.take_call_log();
        assert!(
            log.iter()
                .any(|l| l.contains("set_vcp") && l.contains("0x10") && l.contains("55")),
            "should restore config default 55: {log:?}"
        );
    }

    // ── Task 6 test 5: post-write verification + rollback (NEW behavior) ────

    /// RED-first (Task 6): before `verify_brightness_zero_write` existed,
    /// `blank()` never read back its own write — this test is exactly what
    /// fails without it (see the report for the pasted RED output from
    /// before the production change: `blank()` returned `Ok(())` and only
    /// one `set_vcp` call was logged instead of two).
    ///
    /// Script: initial read 73 (first blank -> would-be saved value), write
    /// 0 succeeds, the post-write verification readback FAILS, so the
    /// controller rolls back to 73 (first-blank-wins: no prior
    /// `saved_brightness` exists yet, so the rollback target is this
    /// blank's own pre-write reading) — that rollback write succeeds, but
    /// `blank()` still returns the ORIGINAL verification error, never `Ok`.
    #[tokio::test]
    async fn failed_post_write_verification_rolls_back_before_returning_error() {
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Err("no".into()));
            f
        });
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();

        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, Ok(73));
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, 0, Ok(()));
        fake.expect_get(
            "i2c-dev:56 DEL DELL U2723QE",
            VCP_BRIGHTNESS,
            Err("readback failed".into()),
        );
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, 73, Ok(()));

        let err = ctrl.blank(BlankMode::BrightnessZero).await.unwrap_err();
        assert!(
            err.error.contains("failed to verify brightness-zero write"),
            "blank must surface the ORIGINAL verification error: {err}"
        );
        assert!(
            err.error.contains("readback failed"),
            "the original readback error must be present, not swallowed by \
             the (successful) rollback: {err}"
        );

        // Rollback must not silently succeed into an Ok blank — the panel
        // write is unverified, so the caller must be told it failed even
        // though the panel is now safely back at 73.
        assert!(
            !err.error.to_lowercase().contains("rollback") || !err.error.contains("also failed"),
            "a SUCCESSFUL rollback must not be reported as a rollback \
             failure: {err}"
        );

        // Exact set_vcp sequence (write then rollback restore) is pinned
        // separately by `failed_post_write_verification_rollback_set_call_sequence`.
        let log = fake.take_call_log();
        assert_eq!(
            log.iter().filter(|l| l.starts_with("set_vcp")).count(),
            2,
            "exactly the write and the rollback restore, no retry loop: {log:?}"
        );
    }

    /// Same scenario as the readback-failure test above, but asserting the
    /// exact `set_vcp` call sequence via a single call-log drain: the
    /// write (`0x10` -> 0) followed by the rollback (`0x10` -> 73, the
    /// saved/pre-write value) — exactly two set calls, no controller-level
    /// retry loop duplicating either one.
    #[tokio::test]
    async fn failed_post_write_verification_rollback_set_call_sequence() {
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Err("no".into()));
            f
        });
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();

        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, Ok(73));
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, 0, Ok(()));
        fake.expect_get(
            "i2c-dev:56 DEL DELL U2723QE",
            VCP_BRIGHTNESS,
            Err("readback failed".into()),
        );
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, 73, Ok(()));

        let err = ctrl.blank(BlankMode::BrightnessZero).await.unwrap_err();
        assert!(err.error.contains("readback failed"));

        let log = fake.take_call_log();
        let set_calls: Vec<&String> = log.iter().filter(|l| l.starts_with("set_vcp")).collect();
        assert_eq!(
            set_calls,
            vec![
                "set_vcp(i2c-dev:56 DEL DELL U2723QE, 0x10, 0)",
                "set_vcp(i2c-dev:56 DEL DELL U2723QE, 0x10, 73)",
            ],
            "exactly the write then the rollback restore, in order: {log:?}"
        );

        // saved_brightness must remain unset — verification never
        // succeeded, so this was never established as the operator level
        // (fail-toward-visible: a later successful blank still gets to
        // save its OWN pre-write reading fresh).
        assert_eq!(
            ctrl.state.lock().unwrap().saved_brightness,
            None,
            "a failed (unverified) blank must not establish saved_brightness"
        );
    }

    /// Rollback-target sibling: when a PRIOR blank already established
    /// `saved_brightness`, a later blank's failed verification must roll
    /// back to that EXISTING saved value (first-blank-wins), not to this
    /// blank's own (already-blanked, uninteresting) pre-write reading.
    #[tokio::test]
    async fn failed_post_write_verification_rolls_back_to_first_blank_wins_value() {
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Err("no".into()));
            f
        });
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();

        // First blank establishes saved_brightness = 75 (verifies clean).
        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, Ok(75));
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, 0, Ok(()));
        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, Ok(0));
        ctrl.blank(BlankMode::BrightnessZero).await.unwrap();
        assert_eq!(ctrl.state.lock().unwrap().saved_brightness, Some(75));

        // Second blank: pre-write reading is 0 (already blanked), write
        // succeeds, verification fails -- rollback must target the
        // EXISTING saved 75, not this blank's own pre-write reading (0).
        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, Ok(0));
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, 0, Ok(()));
        fake.expect_get(
            "i2c-dev:56 DEL DELL U2723QE",
            VCP_BRIGHTNESS,
            Err("readback failed".into()),
        );
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, 75, Ok(()));

        let err = ctrl.blank(BlankMode::BrightnessZero).await.unwrap_err();
        assert!(err.error.contains("readback failed"));

        let log = fake.take_call_log();
        assert!(
            log.iter()
                .any(|l| l == "set_vcp(i2c-dev:56 DEL DELL U2723QE, 0x10, 75)"),
            "rollback must restore the first-blank-wins saved value 75, \
             not the second blank's own pre-write reading of 0: {log:?}"
        );
        assert_eq!(
            ctrl.state.lock().unwrap().saved_brightness,
            Some(75),
            "the existing saved_brightness must survive a failed second blank"
        );
    }

    /// Rollback FAILURE sibling: if the rollback write itself also fails,
    /// that failure is appended as detail to the ORIGINAL verification
    /// error — never substituted for it, never swallowed.
    #[tokio::test]
    async fn failed_post_write_verification_rollback_failure_attaches_as_detail() {
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Err("no".into()));
            f
        });
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();

        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, Ok(73));
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, 0, Ok(()));
        fake.expect_get(
            "i2c-dev:56 DEL DELL U2723QE",
            VCP_BRIGHTNESS,
            Err("readback failed".into()),
        );
        fake.expect_set(
            "i2c-dev:56 DEL DELL U2723QE",
            VCP_BRIGHTNESS,
            73,
            Err("rollback write failed".into()),
        );

        let err = ctrl.blank(BlankMode::BrightnessZero).await.unwrap_err();
        assert!(
            err.error.contains("readback failed"),
            "original verification error must still be present: {err}"
        );
        assert!(
            err.error.contains("rollback")
                && err.error.contains("also failed")
                && err.error.contains("rollback write failed"),
            "rollback failure must be attached as detail on the SAME error: {err}"
        );
    }

    #[tokio::test]
    async fn blank_power_off_requires_d6() {
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Err("no".into()));
            f
        });
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::PowerOff,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();

        let err = ctrl.blank(BlankMode::PowerOff).await.unwrap_err();
        assert!(
            err.error.contains("not supported"),
            "error should mention D6 not supported: {err}"
        );
    }

    #[tokio::test]
    async fn blank_power_off_fails_when_readback_stays_on() {
        let fake = Arc::new(single_display_vcp());
        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Ok(D6_ON));
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::PowerOff,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();

        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, D6_OFF, Ok(()));
        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Ok(D6_ON));

        let err = ctrl.blank(BlankMode::PowerOff).await.unwrap_err();
        assert!(
            err.error.contains("post-write verification mismatch"),
            "power-off must fail when D6 still reports on: {err}"
        );
        assert_eq!(ctrl.state.lock().unwrap().last_blank_mode, None);
    }

    #[tokio::test]
    async fn blank_power_off_succeeds_when_readback_confirms_off() {
        let fake = Arc::new(single_display_vcp());
        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Ok(D6_ON));
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::PowerOff,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();

        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, D6_OFF, Ok(()));
        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Ok(D6_OFF));

        ctrl.blank(BlankMode::PowerOff).await.unwrap();
        assert_eq!(
            ctrl.state.lock().unwrap().last_blank_mode,
            Some(BlankMode::PowerOff)
        );
    }

    #[tokio::test]
    async fn blank_power_off_accepts_every_mccs_off_state_readback() {
        for readback in [0x02, 0x03, 0x04] {
            let fake = Arc::new(single_display_vcp());
            fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Ok(D6_ON));
            let mut ctrl = DdcciController::with_ops(
                None,
                80,
                BlankMode::PowerOff,
                Arc::clone(&fake) as Arc<dyn VcpOps>,
                &PanelLocks::new(),
            );
            ctrl.probe().await.unwrap();

            fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, D6_OFF, Ok(()));
            fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Ok(readback));

            ctrl.blank(BlankMode::PowerOff)
                .await
                .unwrap_or_else(|e| panic!("readback {readback:#04x} is an off state: {e}"));
            assert_eq!(
                ctrl.state.lock().unwrap().last_blank_mode,
                Some(BlankMode::PowerOff),
                "readback {readback:#04x}"
            );
        }
    }

    #[tokio::test]
    async fn blank_power_off_fails_when_readback_is_outside_mccs_range() {
        let fake = Arc::new(single_display_vcp());
        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Ok(D6_ON));
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::PowerOff,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();

        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, D6_OFF, Ok(()));
        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Ok(0x00));

        let err = ctrl.blank(BlankMode::PowerOff).await.unwrap_err();
        assert!(
            err.error.contains("read back 0"),
            "an out-of-range D6 value is no evidence of off: {err}"
        );
        assert_eq!(ctrl.state.lock().unwrap().last_blank_mode, None);
    }

    #[tokio::test]
    async fn blank_power_off_tolerates_readback_transport_error() {
        let fake = Arc::new(single_display_vcp());
        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Ok(D6_ON));
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::PowerOff,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();

        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, D6_OFF, Ok(()));
        fake.expect_get(
            "i2c-dev:56 DEL DELL U2723QE",
            VCP_POWER,
            Err("panel stopped responding after power-off".into()),
        );

        ctrl.blank(BlankMode::PowerOff).await.unwrap();
        assert_eq!(
            ctrl.state.lock().unwrap().last_blank_mode,
            Some(BlankMode::PowerOff)
        );
    }

    #[tokio::test]
    async fn wake_after_power_off_sends_d6_on_only() {
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Ok(D6_ON));
            f
        });
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::PowerOff,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();

        // Blank with PowerOff
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, D6_OFF, Ok(()));
        ctrl.blank(BlankMode::PowerOff).await.unwrap();

        // Wake — D6_ON only. A PowerOff blank never touched brightness, so
        // wake must not write VCP 0x10 (that write clobbers whatever
        // brightness the operator set between blank and wake — the
        // live-caught bug this fix addresses).
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, D6_ON, Ok(()));
        ctrl.wake().await.unwrap();

        let log = fake.take_call_log();
        assert!(
            log.iter()
                .any(|l| l.contains("set_vcp") && l.contains("0xD6") && l.contains('1')),
            "wake should call D6_ON: {log:?}"
        );
        assert!(
            !log.iter()
                .any(|l| l.contains("set_vcp") && l.contains("0x10")),
            "wake after a PowerOff blank must NOT write brightness (0x10): {log:?}"
        );
    }

    /// Pin (#32): if the D6-on write itself fails on wake, that failure
    /// must propagate as a `CmdFailure` carrying `E_DISPLAY_IO` and the
    /// underlying write error -- not be swallowed. Only one D6-on write
    /// should be attempted, and (since the preceding blank was `PowerOff`,
    /// which never touches brightness) no brightness write should happen
    /// either.
    #[tokio::test]
    async fn wake_after_power_off_propagates_d6_on_error() {
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Ok(D6_ON));
            f
        });
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::PowerOff,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();

        // Blank with PowerOff -- succeeds.
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, D6_OFF, Ok(()));
        ctrl.blank(BlankMode::PowerOff).await.unwrap();

        // Wake's D6-on write fails.
        fake.expect_set(
            "i2c-dev:56 DEL DELL U2723QE",
            VCP_POWER,
            D6_ON,
            Err("write failed".into()),
        );
        let err = ctrl.wake().await.unwrap_err();
        assert!(
            err.error.contains("E_DISPLAY_IO"),
            "wake failure must carry E_DISPLAY_IO: {err}"
        );
        assert!(
            err.error.contains("failed to set power on: write failed"),
            "wake failure must surface the underlying write error: {err}"
        );

        let log = fake.take_call_log();
        // The blank() call above also logs a `0xD6` write (D6_OFF, value
        // 5); filter on the D6_ON value (1) specifically, same idiom as
        // `wake_after_power_off_sends_d6_on_only`, so this only counts
        // wake's D6-on attempt.
        assert_eq!(
            log.iter()
                .filter(|l| l.contains("set_vcp") && l.contains("0xD6") && l.contains('1'))
                .count(),
            1,
            "wake should attempt the D6-on write exactly once: {log:?}"
        );
        assert!(
            !log.iter()
                .any(|l| l.contains("set_vcp") && l.contains("0x10")),
            "a failed D6-on write must not fall through to a brightness write: {log:?}"
        );
    }

    /// RED-first regression for the `BrightnessZero` arm: a D6-on write
    /// failure on wake must propagate as a `CmdFailure` carrying
    /// `E_DISPLAY_IO` and the underlying write error — not be swallowed.
    /// For a panel that was previously powered off, a failed D6-on leaves
    /// the panel physically dark; the subsequent brightness restore
    /// ACKs at the DDC level regardless (off-state panels still ack
    /// writes), so a swallowed D6-on error turns `wake()` into a
    /// false-success while the screen stays black — the project's worst
    /// failure mode. The D6-on write must therefore fail wake BEFORE
    /// the brightness restore is treated as success, and
    /// `saved_brightness` must NOT be cleared (a future blank must
    /// re-save the operator's current level — clearing on a
    /// false-success would lock in stale state and force a manual
    /// brightness retune).
    #[tokio::test]
    async fn brightness_zero_wake_propagates_d6_on_failure() {
        let fake = Arc::new({
            let f = single_display_vcp();
            // probe: D6 is supported so the wake path takes the D6-on branch.
            f.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Ok(D6_ON));
            f
        });
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();

        // Blank with BrightnessZero — saves 75, zeroes brightness.
        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, Ok(75));
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, 0, Ok(()));
        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, Ok(0));
        ctrl.blank(BlankMode::BrightnessZero).await.unwrap();
        assert_eq!(
            ctrl.state.lock().unwrap().saved_brightness,
            Some(75),
            "precondition: blank must save 75"
        );

        // Wake's D6-on write fails — must propagate, must NOT fall through
        // to a brightness restore, must NOT clear saved_brightness.
        fake.expect_set(
            "i2c-dev:56 DEL DELL U2723QE",
            VCP_POWER,
            D6_ON,
            Err("write failed".into()),
        );
        // Scripted brightness restore — its presence in the script lets
        // the test also assert the call log never records a 75 set on
        // the wake path.
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, 75, Ok(()));

        let err = ctrl.wake().await.unwrap_err();
        assert!(
            err.error.contains("E_DISPLAY_IO"),
            "wake failure must carry E_DISPLAY_IO: {err}"
        );
        assert!(
            err.error.contains("failed to set power on"),
            "wake failure must name the failed op: {err}"
        );
        assert!(
            err.error.contains("write failed"),
            "wake failure must surface the underlying write error: {err}"
        );

        let log = fake.take_call_log();
        // D6-on attempted exactly once; if a D6-on failure is being
        // propagated, no brightness restore should appear on the log.
        assert_eq!(
            log.iter()
                .filter(|l| l.contains("set_vcp") && l.contains("0xD6") && l.contains('1'))
                .count(),
            1,
            "wake should attempt the D6-on write exactly once: {log:?}"
        );
        // The blank already wrote a 0x10=0 set; filter on the saved
        // value (75) to confirm the wake path did NOT also write it.
        assert!(
            !log.iter()
                .any(|l| l.contains("set_vcp") && l.contains("0x10") && l.contains("75")),
            "a failed D6-on write must not fall through to a 0x10=75 \
             brightness restore: {log:?}"
        );
        // Plan trap: clearing saved_brightness on a false-success
        // would leave the next blank with no recovery level if the
        // panel is still dark. The state must remain so a future blank
        // re-saves fresh.
        assert_eq!(
            ctrl.state.lock().unwrap().saved_brightness,
            Some(75),
            "saved_brightness must NOT be cleared on wake failure — \
             clearing on a false-success leaves the next blank with \
             no recovery level for an actually-dark panel"
        );
    }

    /// RED-first regression for the live-caught bug: `wake()` used to
    /// unconditionally restore brightness even when the preceding blank
    /// was `PowerOff` (which never touched brightness), silently
    /// clobbering the operator's brightness (e.g. 100 → 80 config
    /// default) on every presence-driven wake of a power-off display.
    #[tokio::test]
    async fn power_off_wake_does_not_write_brightness() {
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Ok(D6_ON));
            f
        });
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::PowerOff,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();

        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, D6_OFF, Ok(()));
        ctrl.blank(BlankMode::PowerOff).await.unwrap();

        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, D6_ON, Ok(()));
        ctrl.wake().await.unwrap();

        let log = fake.take_call_log();
        assert!(
            !log.iter()
                .any(|l| l.contains("set_vcp") && l.contains("0x10")),
            "power-off wake must not write brightness VCP 0x10: {log:?}"
        );
    }

    /// Restart-fallback: a fresh controller (no `last_blank_mode` yet)
    /// whose configured primary mode is `PowerOff` must wake via D6-on
    /// only — the same as an in-session `PowerOff` blank/wake cycle.
    #[tokio::test]
    async fn restart_fallback_power_off_primary_wake_does_not_write_brightness() {
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Ok(D6_ON));
            f
        });
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::PowerOff,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();

        // No blank() call — simulates a daemon restart mid-blank.
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, D6_ON, Ok(()));
        ctrl.wake().await.unwrap();

        let log = fake.take_call_log();
        assert!(
            !log.iter()
                .any(|l| l.contains("set_vcp") && l.contains("0x10")),
            "restart fallback to PowerOff primary must not write brightness: {log:?}"
        );
    }

    /// Restart-fallback: a fresh controller (no `last_blank_mode` yet)
    /// whose configured primary mode is `BrightnessZero` must still wake
    /// via the config-default brightness restore.
    #[tokio::test]
    async fn restart_fallback_brightness_zero_primary_wake_restores_config_default() {
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Err("no".into()));
            f
        });
        let mut ctrl = DdcciController::with_ops(
            None,
            62,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();

        // No blank() call — simulates a daemon restart mid-blank.
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, 62, Ok(()));
        ctrl.wake().await.unwrap();

        let log = fake.take_call_log();
        assert!(
            log.iter()
                .any(|l| l.contains("set_vcp") && l.contains("0x10") && l.contains("62")),
            "restart fallback to BrightnessZero primary should restore config default 62: {log:?}"
        );
    }

    // ── T5: usage-hours decode (pin test 3) ──────────────────────────────────

    #[test]
    fn decode_usage_hours_probe_ground_truth() {
        // spec §4.3 pin: the exact raw reply captured against real hardware
        // during the 2026-07-09 probe.
        assert_eq!(decode_usage_hours([0x00, 0x00, 0x03, 0xC6]), 966);
    }

    #[test]
    fn decode_usage_hours_wide_decode() {
        // A value that would overflow `u16` (hence `get_vcp_raw`, not
        // `get_vcp`), exercising the `ml` high-order byte.
        assert_eq!(decode_usage_hours([0x00, 0x01, 0x00, 0x00]), 65536);
    }

    #[tokio::test]
    async fn read_usage_hours_decodes_scripted_c0_via_controller() {
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Err("no".into()));
            f
        });
        let locks = PanelLocks::new();
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &locks,
        );
        ctrl.probe().await.unwrap();

        fake.expect_get_raw(
            "i2c-dev:56 DEL DELL U2723QE",
            VCP_USAGE_HOURS,
            Ok([0x00, 0x00, 0x03, 0xC6]),
        );
        assert_eq!(ctrl.read_usage_hours().await, Some(966));
    }

    /// Task 6 test 3: this is deliberately the SAME shape as
    /// `read_usage_hours_decodes_scripted_c0_via_controller` above (which
    /// already pins the real-hardware-captured 0x03C6 -> 966 decode) —
    /// checked first and found already covered, so this extends rather
    /// than duplicates it: a different raw encoding (0x1234, exercising the
    /// `sh`/`sl` bytes with a non-hardware-derived round value) plus an
    /// explicit assertion on the call log, proving VCP 0xC0 flows through
    /// `get_vcp_raw` with the exact opcode (not `get_vcp`, which cannot
    /// represent values > u16, and not some other code).
    #[tokio::test]
    async fn usage_hours_reads_raw_c0_opcode() {
        let ident = "i2c-dev:56 DEL DELL U2723QE";
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get(ident, VCP_POWER, Err("no".into()));
            f
        });
        let locks = PanelLocks::new();
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &locks,
        );
        ctrl.probe().await.unwrap();
        let _ = fake.take_call_log(); // drain probe's own D6 read before scripting

        // 0x1234 = 4660 = (ml=0x00 << 16) | (sh=0x12 << 8) | sl=0x34.
        fake.expect_get_raw(ident, VCP_USAGE_HOURS, Ok([0x00, 0x00, 0x12, 0x34]));

        assert_eq!(ctrl.read_usage_hours().await, Some(0x1234));

        let log = fake.take_call_log();
        assert_eq!(
            log,
            vec![format!("get_vcp_raw({ident}, 0x{VCP_USAGE_HOURS:02X})")],
            "read_usage_hours must flow through exactly one get_vcp_raw(0xC0) \
             call, not get_vcp or any other opcode: {log:?}"
        );
    }

    #[tokio::test]
    async fn ddcci_input_source_uses_raw_0x60_at_sampler_priority() {
        let ident = "i2c-dev:56 DEL DELL U2723QE";
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get(ident, VCP_POWER, Err("no".into()));
            f
        });
        let locks = PanelLocks::new();
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &locks,
        );
        ctrl.probe().await.unwrap();
        let _ = fake.take_call_log();
        fake.expect_get_raw(ident, VCP_INPUT_SOURCE, Ok([0xFF, 0xFF, 0x00, 0x11]));

        assert_eq!(ctrl.read_input_source_sampled().await, Ok(Some(0x11)));
        assert_eq!(
            fake.take_call_log(),
            vec![format!("get_vcp_raw({ident}, 0x{VCP_INPUT_SOURCE:02X})")]
        );
    }

    #[tokio::test]
    async fn input_source_reads_distinguish_a_value_from_a_transport_error() {
        let ident = "i2c-dev:56 DEL DELL U2723QE";
        let fake = Arc::new(single_display_vcp());
        fake.expect_get(ident, VCP_POWER, Err("no".into()));
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::PowerOff,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();

        fake.expect_get_raw(ident, VCP_INPUT_SOURCE, Ok([0xff, 0xff, 0, 0x11]));
        assert_eq!(
            ctrl.read_input_source().await,
            Ok(Some(0x11)),
            "the command read must return the decoded input from the panel"
        );

        fake.expect_get_raw(ident, VCP_INPUT_SOURCE, Err("bus timeout".into()));
        assert_eq!(
            ctrl.read_input_source_sampled().await,
            Err("bus timeout".into()),
            "a transport error must not be reported as a skipped sample"
        );
    }

    #[tokio::test]
    async fn ensure_powered_on_writes_d6_on_only_when_in_standby() {
        let ident = "i2c-dev:56 DEL DELL U2723QE";
        let fake = Arc::new(single_display_vcp());
        fake.expect_get(ident, VCP_POWER, Ok(D6_ON));
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::PowerOff,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();
        let _ = fake.take_call_log();
        fake.expect_get(ident, VCP_POWER, Ok(D6_OFF));
        fake.expect_set(ident, VCP_POWER, D6_ON, Ok(()));
        assert_eq!(ctrl.ensure_powered_on().await, Ok(true));
        assert_eq!(
            fake.set_calls(),
            vec![(VCP_POWER, D6_ON, VcpPriority::Command)]
        );
        fake.expect_get(ident, VCP_POWER, Ok(D6_ON));
        fake.expect_set(ident, VCP_POWER, D6_ON, Ok(()));
        assert_eq!(ctrl.ensure_powered_on().await, Ok(false));
        assert_eq!(fake.set_calls().len(), 1);
    }

    #[tokio::test]
    async fn ensure_powered_on_never_writes_standby() {
        let ident = "i2c-dev:56 DEL DELL U2723QE";
        let fake = Arc::new(single_display_vcp());
        fake.expect_get(ident, VCP_POWER, Ok(D6_ON));
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::PowerOff,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();
        for value in [D6_OFF, 0x02, D6_ON] {
            fake.expect_get(ident, VCP_POWER, Ok(value));
            if value != D6_ON {
                fake.expect_set(ident, VCP_POWER, D6_ON, Ok(()));
            }
            let _ = ctrl.ensure_powered_on().await;
        }
        assert!(
            fake.set_calls()
                .iter()
                .all(|(code, value, _)| *code != VCP_POWER || *value == D6_ON)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn power_on_timestamp_tracks_only_successful_writes() {
        let ident = "i2c-dev:56 DEL DELL U2723QE";
        let fake = Arc::new(single_display_vcp());
        fake.expect_get(ident, VCP_POWER, Ok(D6_ON));
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::PowerOff,
            fake.clone(),
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();
        assert_eq!(ctrl.last_power_on(), None);
        fake.expect_get(ident, VCP_POWER, Ok(D6_ON));
        assert_eq!(ctrl.ensure_powered_on().await, Ok(false));
        assert_eq!(ctrl.last_power_on(), None);
        fake.expect_get(ident, VCP_POWER, Ok(D6_OFF));
        fake.expect_set(ident, VCP_POWER, D6_ON, Err("write failed".into()));
        assert!(ctrl.ensure_powered_on().await.is_err());
        assert_eq!(ctrl.last_power_on(), None);
        fake.expect_get(ident, VCP_POWER, Ok(D6_OFF));
        fake.expect_set(ident, VCP_POWER, D6_ON, Ok(()));
        assert_eq!(ctrl.ensure_powered_on().await, Ok(true));
        let written = tokio::time::Instant::now();
        assert_eq!(ctrl.last_power_on(), Some(written));
        tokio::time::advance(Duration::from_secs(1)).await;
        fake.expect_get(ident, VCP_POWER, Ok(D6_ON));
        assert_eq!(ctrl.ensure_powered_on().await, Ok(false));
        assert_eq!(ctrl.last_power_on(), Some(written));
    }

    #[tokio::test(start_paused = true)]
    async fn wake_records_power_on_in_both_modes() {
        let ident = "i2c-dev:56 DEL DELL U2723QE";
        for mode in [BlankMode::PowerOff, BlankMode::BrightnessZero] {
            let fake = Arc::new(single_display_vcp());
            fake.expect_get(ident, VCP_POWER, Ok(D6_ON));
            let mut ctrl =
                DdcciController::with_ops(None, 80, mode, fake.clone(), &PanelLocks::new());
            ctrl.probe().await.unwrap();
            fake.expect_set(ident, VCP_POWER, D6_ON, Err("write failed".into()));
            assert!(ctrl.wake().await.is_err());
            assert_eq!(ctrl.last_power_on(), None, "{mode:?}: failed write");
            fake.expect_set(ident, VCP_POWER, D6_ON, Ok(()));
            if mode == BlankMode::BrightnessZero {
                fake.expect_set(ident, VCP_BRIGHTNESS, 80, Ok(()));
            }
            ctrl.wake().await.unwrap();
            assert_eq!(
                ctrl.last_power_on(),
                Some(tokio::time::Instant::now()),
                "{mode:?}: successful write"
            );
        }
    }

    #[tokio::test]
    async fn write_input_source_uses_0x60_at_command_priority() {
        let ident = "i2c-dev:56 DEL DELL U2723QE";
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get(ident, VCP_POWER, Err("no".into()));
            f
        });
        let locks = PanelLocks::new();
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &locks,
        );
        ctrl.probe().await.unwrap();
        let _ = fake.take_call_log();
        fake.expect_set(ident, VCP_INPUT_SOURCE, 0x12, Ok(()));
        fake.expect_get(ident, VCP_INPUT_SOURCE, Ok(0x12));

        ctrl.write_input_source(InputSourceTarget {
            write_code: 0x12,
            expected_readback: dormant_core::traits::InputSourceReadback::Exact(0x12),
        })
        .await
        .unwrap();

        assert_eq!(
            fake.set_calls(),
            vec![(VCP_INPUT_SOURCE, 0x12, VcpPriority::Command)]
        );
        assert_eq!(
            fake.take_call_log(),
            vec![
                format!("set_vcp({ident}, 0x{VCP_INPUT_SOURCE:02X}, 18)"),
                format!("get_vcp({ident}, 0x{VCP_INPUT_SOURCE:02X})"),
            ]
        );
    }

    #[tokio::test]
    async fn input_source_write_accepts_distinct_semantic_readback_alias() {
        let ident = "i2c-dev:56 DEL DELL U2723QE";
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get(ident, VCP_POWER, Err("no".into()));
            f
        });
        let locks = PanelLocks::new();
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &locks,
        );
        ctrl.probe().await.unwrap();
        let _ = fake.take_call_log();
        fake.expect_set(ident, VCP_INPUT_SOURCE, 0x15, Ok(()));
        fake.expect_get(ident, VCP_INPUT_SOURCE, Ok(0x10));

        ctrl.write_input_source(InputSourceTarget {
            write_code: 0x15,
            expected_readback: dormant_core::traits::InputSourceReadback::Exact(0x10),
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn input_source_write_requires_readback_to_differ_from_local_input() {
        let ident = "i2c-dev:56 DEL DELL U2723QE";
        let fake = Arc::new(single_display_vcp());
        fake.expect_get(ident, VCP_POWER, Err("no".into()));
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::PowerOff,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();
        let target = InputSourceTarget {
            write_code: 0x15,
            expected_readback: InputSourceReadback::DifferentFrom(0x10),
        };

        fake.expect_set(ident, VCP_INPUT_SOURCE, 0x15, Ok(()));
        fake.expect_get(ident, VCP_INPUT_SOURCE, Ok(0x10));
        let error = ctrl
            .write_input_source(target)
            .await
            .expect_err("a readback still on the local input must be rejected");
        assert!(error.error.contains("expected DifferentFrom(0x10)"));

        fake.expect_set(ident, VCP_INPUT_SOURCE, 0x15, Ok(()));
        fake.expect_get(ident, VCP_INPUT_SOURCE, Ok(0x11));
        ctrl.write_input_source(target)
            .await
            .expect("a readback on any different input must be accepted");
    }

    #[tokio::test]
    async fn input_source_write_rejects_genuine_wrong_readback() {
        let ident = "i2c-dev:56 DEL DELL U2723QE";
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get(ident, VCP_POWER, Err("no".into()));
            f
        });
        let locks = PanelLocks::new();
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &locks,
        );
        ctrl.probe().await.unwrap();
        let _ = fake.take_call_log();
        fake.expect_set(ident, VCP_INPUT_SOURCE, 0x15, Ok(()));
        fake.expect_get(ident, VCP_INPUT_SOURCE, Ok(0x11));

        let error = ctrl
            .write_input_source(InputSourceTarget {
                write_code: 0x15,
                expected_readback: dormant_core::traits::InputSourceReadback::Exact(0x10),
            })
            .await
            .unwrap_err();

        assert!(error.error.contains("wrote 0x15"));
        assert!(error.error.contains("expected Exact(0x10)"));
        assert!(error.error.contains("observed 0x11"));
    }

    #[tokio::test]
    async fn write_input_source_errors_when_readback_disagrees() {
        let ident = "i2c-dev:56 DEL DELL U2723QE";
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get(ident, VCP_POWER, Err("no".into()));
            f
        });
        let locks = PanelLocks::new();
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &locks,
        );
        ctrl.probe().await.unwrap();
        let _ = fake.take_call_log();
        fake.expect_set(ident, VCP_INPUT_SOURCE, 0x10, Ok(()));
        fake.expect_get(ident, VCP_INPUT_SOURCE, Ok(0x0f));

        let error = ctrl
            .write_input_source(InputSourceTarget {
                write_code: 0x10,
                expected_readback: dormant_core::traits::InputSourceReadback::Exact(0x10),
            })
            .await
            .unwrap_err();

        assert!(
            error
                .error
                .contains("input-source write verification mismatch")
        );
        assert!(error.error.contains("wrote 0x10"));
        assert!(error.error.contains("expected Exact(0x10)"));
        assert!(error.error.contains("observed 0x0f"));
        assert_eq!(
            fake.take_call_log(),
            vec![
                format!("set_vcp({ident}, 0x{VCP_INPUT_SOURCE:02X}, 16)"),
                format!("get_vcp({ident}, 0x{VCP_INPUT_SOURCE:02X})"),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn input_source_verification_waits_through_the_resync_window() {
        let ident = "i2c-dev:56 DEL DELL U2723QE";
        let fake = Arc::new(single_display_vcp());
        fake.expect_get(ident, VCP_POWER, Err("no".into()));
        let locks = PanelLocks::new();
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &locks,
        );
        ctrl.probe().await.unwrap();
        fake.expect_set(ident, VCP_INPUT_SOURCE, 0x10, Ok(()));
        for _ in 0..4 {
            fake.expect_get(ident, VCP_INPUT_SOURCE, Err("bus timeout".into()));
        }
        fake.expect_get(ident, VCP_INPUT_SOURCE, Ok(0x10));

        let start = tokio::time::Instant::now();
        ctrl.write_input_source(InputSourceTarget {
            write_code: 0x10,
            expected_readback: InputSourceReadback::Exact(0x10),
        })
        .await
        .expect("the fifth verification read must succeed");

        let elapsed = start.elapsed();
        assert!(
            (Duration::from_millis(3500)..=Duration::from_millis(3510)).contains(&elapsed),
            "verification must wait through the 3.5 s resync window, got {elapsed:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn write_input_source_errors_when_readback_fails() {
        let ident = "i2c-dev:56 DEL DELL U2723QE";
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get(ident, VCP_POWER, Err("no".into()));
            f
        });
        let locks = PanelLocks::new();
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &locks,
        );
        ctrl.probe().await.unwrap();
        let _ = fake.take_call_log();
        fake.expect_set(ident, VCP_INPUT_SOURCE, 0x10, Ok(()));
        // Five failed readbacks exhaust the full escalating retry schedule.
        for _ in 0..5 {
            fake.expect_get(
                ident,
                VCP_INPUT_SOURCE,
                Err("DDC/CI I2C error: bus timeout".into()),
            );
        }

        let error = ctrl
            .write_input_source(InputSourceTarget {
                write_code: 0x10,
                expected_readback: dormant_core::traits::InputSourceReadback::Exact(0x10),
            })
            .await
            .unwrap_err();

        assert!(
            error
                .error
                .contains("input-source write verification read failed"),
            "error must mention verification read failure: {}",
            error.error
        );
        assert!(
            error.error.contains("after 5 attempts"),
            "error must report retry count: {}",
            error.error
        );
    }

    /// A transport-level read failure is retried; a clean read on the second
    /// attempt verifies successfully — the write is reported as `Ok`.
    #[tokio::test(start_paused = true)]
    async fn write_input_source_retries_verification_read_and_succeeds() {
        let ident = "i2c-dev:56 DEL DELL U2723QE";
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get(ident, VCP_POWER, Err("no".into()));
            f
        });
        let locks = PanelLocks::new();
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &locks,
        );
        ctrl.probe().await.unwrap();
        let _ = fake.take_call_log();
        fake.expect_set(ident, VCP_INPUT_SOURCE, 0x10, Ok(()));
        // First readback fails (transport), second succeeds.
        fake.expect_get(
            ident,
            VCP_INPUT_SOURCE,
            Err("DDC/CI I2C error: bus timeout".into()),
        );
        fake.expect_get(ident, VCP_INPUT_SOURCE, Ok(0x10));

        ctrl.write_input_source(InputSourceTarget {
            write_code: 0x10,
            expected_readback: dormant_core::traits::InputSourceReadback::Exact(0x10),
        })
        .await
        .unwrap();

        assert_eq!(
            fake.take_call_log(),
            vec![
                format!("set_vcp({ident}, 0x{VCP_INPUT_SOURCE:02X}, 16)"),
                format!("get_vcp({ident}, 0x{VCP_INPUT_SOURCE:02X})"),
                format!("get_vcp({ident}, 0x{VCP_INPUT_SOURCE:02X})"),
            ]
        );
    }

    /// A clean read that returns a semantically wrong value fails immediately —
    /// no retries are wasted on a panel that genuinely disagrees.
    #[tokio::test(start_paused = true)]
    async fn write_input_source_fails_immediately_on_semantic_mismatch_no_retry() {
        let ident = "i2c-dev:56 DEL DELL U2723QE";
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get(ident, VCP_POWER, Err("no".into()));
            f
        });
        let locks = PanelLocks::new();
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &locks,
        );
        ctrl.probe().await.unwrap();
        let _ = fake.take_call_log();
        fake.expect_set(ident, VCP_INPUT_SOURCE, 0x10, Ok(()));
        // Clean read but wrong value — must fail immediately without retry.
        fake.expect_get(ident, VCP_INPUT_SOURCE, Ok(0x0f));

        let error = ctrl
            .write_input_source(InputSourceTarget {
                write_code: 0x10,
                expected_readback: dormant_core::traits::InputSourceReadback::Exact(0x10),
            })
            .await
            .unwrap_err();

        assert!(error.error.contains("verification mismatch"));
        // Only one get_vcp call — no retry on semantic mismatch.
        assert_eq!(
            fake.take_call_log(),
            vec![
                format!("set_vcp({ident}, 0x{VCP_INPUT_SOURCE:02X}, 16)"),
                format!("get_vcp({ident}, 0x{VCP_INPUT_SOURCE:02X})"),
            ]
        );
    }

    #[tokio::test]
    async fn write_input_source_succeeds_when_readback_matches() {
        let ident = "i2c-dev:56 DEL DELL U2723QE";
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get(ident, VCP_POWER, Err("no".into()));
            f
        });
        let locks = PanelLocks::new();
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &locks,
        );
        ctrl.probe().await.unwrap();
        let _ = fake.take_call_log();
        fake.expect_set(ident, VCP_INPUT_SOURCE, 0x10, Ok(()));
        fake.expect_get(ident, VCP_INPUT_SOURCE, Ok(0x10));

        ctrl.write_input_source(InputSourceTarget {
            write_code: 0x10,
            expected_readback: dormant_core::traits::InputSourceReadback::Exact(0x10),
        })
        .await
        .unwrap();

        assert_eq!(
            fake.take_call_log(),
            vec![
                format!("set_vcp({ident}, 0x{VCP_INPUT_SOURCE:02X}, 16)"),
                format!("get_vcp({ident}, 0x{VCP_INPUT_SOURCE:02X})"),
            ]
        );
    }

    /// A controller whose startup probe never succeeded heals itself on the
    /// first command instead of failing with "controller not probed" until a
    /// daemon restart (the live Mac wedge: panel held by the peer at boot →
    /// probe failed → every later switch refused even after the panel was
    /// reachable again).
    #[tokio::test(start_paused = true)]
    async fn write_input_source_lazily_probes_when_startup_probe_never_ran() {
        let ident = "i2c-dev:56 DEL DELL U2723QE";
        let fake = Arc::new({
            let f = single_display_vcp();
            // The lazy probe's D6 detection (3 attempts, all failing is fine).
            f.expect_get(ident, VCP_POWER, Err("no".into()));
            f.expect_get(ident, VCP_POWER, Err("no".into()));
            f.expect_get(ident, VCP_POWER, Err("no".into()));
            // The switch write + clean verification readback.
            f.expect_set(ident, VCP_INPUT_SOURCE, 0x10, Ok(()));
            f.expect_get(ident, VCP_INPUT_SOURCE, Ok(0x10));
            f
        });
        let locks = PanelLocks::new();
        let ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &locks,
        );
        // NO ctrl.probe() — simulates the startup probe having failed.

        ctrl.write_input_source(InputSourceTarget {
            write_code: 0x10,
            expected_readback: dormant_core::traits::InputSourceReadback::Exact(0x10),
        })
        .await
        .expect("command must lazily probe and succeed, not report 'controller not probed'");

        // The controller is now probed — identity retained for later commands.
        assert_eq!(ctrl.panel_identity().as_deref(), Some(ident));
    }

    #[tokio::test]
    async fn write_input_source_waits_for_an_inflight_sampler() {
        let ident = "i2c-dev:56 DEL DELL U2723QE";
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get(ident, VCP_POWER, Err("no".into()));
            f
        });
        let locks = PanelLocks::new();
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &locks,
        );
        ctrl.probe().await.unwrap();
        let lock = ctrl
            .panel_lock_for_test()
            .expect("a probed DdcciController has resolved a panel lock");
        fake.expect_set(ident, VCP_INPUT_SOURCE, 0x12, Ok(()));
        fake.expect_get(ident, VCP_INPUT_SOURCE, Ok(0x12));

        let sampler_guard = lock
            .sampler_try()
            .expect("the sampler must acquire an idle panel lock");
        let write = ctrl.write_input_source(InputSourceTarget {
            write_code: 0x12,
            expected_readback: dormant_core::traits::InputSourceReadback::Exact(0x12),
        });
        tokio::pin!(write);
        assert!(
            tokio::time::timeout(Duration::from_millis(25), &mut write)
                .await
                .is_err(),
            "a command write must wait for the in-flight sampler"
        );
        drop(sampler_guard);

        assert_eq!(write.await, Ok(()));
    }

    #[test]
    fn decode_input_source_ignores_maximum_and_rejects_wide_values() {
        assert_eq!(decode_input_source([0xFF, 0xFF, 0x00, 0x11]), Ok(0x11));
        assert_eq!(
            decode_input_source([0x00, 0x00, 0x01, 0x11]),
            Err("input source value exceeds u8: 0x0111".into())
        );
    }

    #[tokio::test]
    async fn input_source_sampler_skips_when_command_waits() {
        let ident = "i2c-dev:56 DEL DELL U2723QE";
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get(ident, VCP_POWER, Err("no".into()));
            f
        });
        let locks = PanelLocks::new();
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &locks,
        );
        ctrl.probe().await.unwrap();
        let lock = ctrl
            .panel_lock_for_test()
            .expect("a probed DdcciController has resolved a panel lock");

        let (acquired_tx, acquired_rx) = std::sync::mpsc::sync_channel(0);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(0);
        let held_lock = Arc::clone(&lock);
        let holder = std::thread::spawn(move || {
            let _guard = held_lock.command_guard();
            acquired_tx
                .send(())
                .expect("test receiver must wait for the command holder");
            release_rx
                .recv()
                .expect("test must release the command holder");
        });
        acquired_rx
            .recv()
            .expect("command holder must acquire the panel lock");

        assert_eq!(
            ctrl.read_input_source_sampled().await,
            Err(crate::vcp_ops::INPUT_SOURCE_SKIPPED.to_string())
        );
        release_tx
            .send(())
            .expect("command holder must still await release");
        holder.join().unwrap();
    }

    #[tokio::test]
    async fn read_input_source_none_when_not_probed() {
        let ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::new(single_display_vcp()) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );

        assert_eq!(ctrl.read_input_source_sampled().await, Ok(None));
    }

    #[tokio::test]
    async fn read_usage_hours_none_when_not_probed() {
        let fake = Arc::new(single_display_vcp());
        let ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        assert_eq!(ctrl.read_usage_hours().await, None);
    }

    // ── T7 fix M1: panel_identity ────────────────────────────────────────────

    /// RED-first (T7 review M1): before probe, no canonical key has been
    /// resolved yet — `panel_identity()` must be the honest `None`, not a
    /// fabricated value.
    #[tokio::test]
    async fn panel_identity_none_before_probe() {
        let fake = Arc::new(single_display_vcp());
        let ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        assert_eq!(ctrl.panel_identity(), None);
    }

    #[tokio::test]
    async fn wear_identity_uses_serial_without_changing_bus_lock() {
        let fake = Arc::new(single_display_vcp());
        let ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        assert_eq!(ctrl.wear_identity(), None);
        for claim in ["AOC:AG326UZD:XK2R9JA000013", "AOC:AG326UZD"] {
            {
                let mut state = ctrl.state.lock().unwrap();
                state.matched_ident = Some("i2c-dev:22800 AOC AG326UZD".into());
                state.claim_identity = Some(claim.into());
            }
            assert_eq!(
                ctrl.panel_identity().as_deref(),
                Some("i2c-dev:22800 AOC AG326UZD")
            );
            let expected = if claim.ends_with("XK2R9JA000013") {
                claim
            } else {
                "i2c-dev:22800 AOC AG326UZD"
            };
            assert_eq!(ctrl.wear_identity().as_deref(), Some(expected));
        }
    }

    /// After probe, `panel_identity()` returns the same canonical
    /// bus-path-derived key as `matched_ident`/the panel lock — panel-
    /// derived, not config-derived, so a wear ledger keyed on this survives
    /// a `[displays.*]` config rename.
    #[tokio::test]
    async fn panel_identity_returns_canonical_key_after_probe() {
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Err("no".into()));
            f
        });
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();
        assert_eq!(
            ctrl.panel_identity().as_deref(),
            Some("i2c-dev:56 DEL DELL U2723QE"),
            "panel_identity must match the canonical key derived during probe"
        );
    }

    // ── T5: canonical key + lock ordering (pin test 4, pin (e)) ─────────────

    /// Pin test 4: probe derives the canonical key and resolves this
    /// panel's lock BEFORE its first physical VCP transaction. Proven by
    /// pre-holding the SAME key's lock (via the same `PanelLocks` registry,
    /// resolved independently of the controller) and observing that
    /// `probe()`'s first transaction genuinely blocks on it — if probe
    /// touched the bus before resolving the canonical key (or resolved a
    /// *different* lock), this transaction would run immediately and the
    /// elapsed-time assertion below would fail.
    #[tokio::test]
    async fn probe_derives_canonical_key_and_serializes_first_transaction_on_it() {
        let ident = "i2c-dev:56 DEL DELL U2723QE";
        let locks = PanelLocks::new();
        let pre_held = locks.get(ident);
        let guard = pre_held.command_guard();

        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get(ident, VCP_POWER, Ok(D6_ON));
            f
        });
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::PowerOff,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &locks,
        );

        let probe_task = tokio::spawn(async move {
            ctrl.probe().await.unwrap();
            ctrl
        });
        // Let the spawned probe reach (and block on) the pre-held lock.
        tokio::time::sleep(Duration::from_millis(40)).await;
        let start = Instant::now();
        drop(guard);
        let ctrl = probe_task.await.unwrap();
        let elapsed = start.elapsed();

        assert!(
            elapsed < Duration::from_secs(2),
            "probe should complete promptly once the pre-held lock is released: {elapsed:?}"
        );
        assert!(
            ctrl.panel_lock_for_test().is_some(),
            "probe must have resolved and stored a panel lock"
        );
        assert!(
            Arc::ptr_eq(&pre_held, &ctrl.panel_lock_for_test().unwrap()),
            "probe's resolved lock must be the SAME Arc<PanelLock> instance \
             pre-held under the identical canonical key — proves the key \
             (ident string) is derived and looked up via the shared \
             PanelLocks registry BEFORE any transaction runs"
        );
    }

    /// Pin (e): two controller instances built from the SAME `PanelLocks`
    /// registry for the same panel identity resolve to ONE `Arc<PanelLock>`
    /// — the property a config reload depends on (spec §4.3: an
    /// old-generation controller and a new-generation controller for the
    /// same physical panel must serialize against each other).
    #[tokio::test]
    async fn two_controllers_same_registry_and_identity_share_one_lock() {
        let locks = PanelLocks::new();
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Err("no".into()));
            f.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Err("no".into()));
            f
        });
        let mut ctrl1 = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &locks,
        );
        let mut ctrl2 = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &locks,
        );
        ctrl1.probe().await.unwrap();
        ctrl2.probe().await.unwrap();

        assert!(Arc::ptr_eq(
            &ctrl1.panel_lock_for_test().unwrap(),
            &ctrl2.panel_lock_for_test().unwrap(),
        ));
    }

    // ── T5: scripted-panic then successful wake (pin (d)) ────────────────────

    #[tokio::test]
    async fn scripted_panic_during_blank_then_successful_wake() {
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Err("no".into()));
            f
        });
        let locks = PanelLocks::new();
        let mut ctrl = DdcciController::with_ops(
            None,
            55,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &locks,
        );
        ctrl.probe().await.unwrap();

        // Blank's brightness-save read panics mid-transaction.
        fake.expect_get_panic("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS);
        let err = ctrl.blank(BlankMode::BrightnessZero).await.unwrap_err();
        assert!(
            err.error.contains("E_DISPLAY_IO"),
            "panicked transaction must surface as a normal CmdFailure, not a \
             process panic: {err}"
        );
        // Pin catch_unwind specifically (not just tokio's own per-task
        // panic isolation, which would ALSO turn the panic into an Err via
        // a raw "spawn_blocking join error: ..." join error and could mask
        // catch_unwind's absence): the error must carry the domain-specific
        // VCP_PANIC sentinel, not a raw join-error string.
        assert!(
            err.error.contains(crate::vcp_ops::VCP_PANIC),
            "panicked transaction must surface the VCP_PANIC sentinel \
             (proves catch_unwind, not just tokio's task-level panic \
             isolation, converted it): {err}"
        );

        // The panel lock must still be usable — a fully independent
        // subsequent wake succeeds normally (no blank was recorded, so
        // wake falls through to the configured primary / restore_brightness
        // default).
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, 55, Ok(()));
        ctrl.wake().await.unwrap();
    }

    // ── T5: relational wake-latency bound (pin (c), P4) ───────────────────────

    /// Wake-path invariant (spec §9#1): a wake's panel-lock wait is bounded
    /// by AT MOST one in-flight physical VCP transaction it collides with —
    /// here, a slow sampler read. Relational (P4): compares wake's elapsed
    /// time against the sampler's OWN measured elapsed time (plus slack),
    /// never a bare wall-clock constant.
    #[tokio::test]
    async fn wake_latency_bounded_by_one_inflight_sampler_read() {
        let ident = "i2c-dev:56 DEL DELL U2723QE";
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get(ident, VCP_POWER, Err("no".into()));
            f
        });
        let locks = PanelLocks::new();
        let mut ctrl = DdcciController::with_ops(
            None,
            80,
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &locks,
        );
        ctrl.probe().await.unwrap();
        let ctrl = Arc::new(ctrl);

        // Script the sampler's slow brightness read + its (unsupported)
        // power read.
        fake.expect_get_delay(ident, VCP_BRIGHTNESS, Duration::from_millis(80));
        fake.expect_get(ident, VCP_BRIGHTNESS, Ok(50));
        fake.expect_get(ident, VCP_POWER, Err("no".into()));

        let sample_ctrl = Arc::clone(&ctrl);
        let sample_task = tokio::spawn(async move { sample_ctrl.read_state_sampled().await });
        // Let the sampler grab the lock and enter its delayed read before
        // the wake arrives.
        tokio::time::sleep(Duration::from_millis(15)).await;

        fake.expect_set(ident, VCP_BRIGHTNESS, 80, Ok(()));
        let wake_start = Instant::now();
        ctrl.wake().await.unwrap();
        let wake_elapsed = wake_start.elapsed();

        sample_task.await.unwrap();
        let sampler_read_elapsed = fake
            .take_last_get_elapsed()
            .expect("sampler's delayed read must have measured its own elapsed time");

        let read_timeout = Duration::from_secs(5);
        // Slack sized for shared CI runners (macos-latest showed 203ms of
        // pure scheduler noise on an 80ms sampler read — PR #78 round 9).
        // The pin still distinguishes the bug class: waiting behind a full
        // sampler QUEUE or the 2s VCP read-timeout lands seconds away from
        // one-transaction + 1s.
        assert!(
            wake_elapsed < sampler_read_elapsed + Duration::from_secs(1),
            "wake_elapsed {wake_elapsed:?} must be bounded by the single \
             in-flight sampler transaction {sampler_read_elapsed:?} + slack \
             — not by any additional unrelated wait"
        );
        assert!(
            wake_elapsed < read_timeout,
            "wake_elapsed {wake_elapsed:?} must stay well under the command timeout"
        );
    }

    /// Daemon restart while the panel is dimmed (brightness physically at 0)
    /// — the first blank reads current=0. A zero reading can be either
    /// blank residue or a genuine operator preference; to fail-toward-visible
    /// the controller refuses to save it, leaving `saved_brightness == None`
    /// so wake falls through to `restore_brightness` (77 here,
    /// operator-configured) — never 0. Config validation rejects a zero
    /// restore default so the fallback is always at least 1.
    #[tokio::test]
    async fn brightness_zero_not_saved_wake_restores_config_default() {
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Err("no".into()));
            f
        });
        let mut ctrl = DdcciController::with_ops(
            None,
            77, // operator-configured restore (non-default to prove config path)
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();

        // Blank reads 0 → saves nothing, sets to 0.
        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, Ok(0));
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, 0, Ok(()));
        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, Ok(0));
        ctrl.blank(BlankMode::BrightnessZero).await.unwrap();

        // Wake — restores config default 77, not 0.
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, 77, Ok(()));
        ctrl.wake().await.unwrap();

        let log = fake.take_call_log();
        // Decisive: wake wrote 77 (config default), not a poisoned restore of 0.
        assert!(
            log.iter()
                .any(|l| l.contains("set_vcp") && l.contains("0x10") && l.contains("77")),
            "wake must restore config default 77, not 0: {log:?}"
        );
        let wake_sets: Vec<&String> = log
            .iter()
            .filter(|l| l.contains("set_vcp") && l.contains("0x10"))
            .collect();
        assert_eq!(
            wake_sets.len(),
            2,
            "one blank set (→0) + one wake set (→77)"
        );
        assert!(wake_sets[1].contains("77"), "second VCP set must be 77");
        // Corroborating: the zero reading was not saved as an operator level.
        assert!(
            ctrl.state.lock().unwrap().saved_brightness.is_none(),
            "pre-blank brightness 0 must not be saved as operator level"
        );
    }

    /// Healthy path: nonzero pre-blank reading IS the operator-chosen level —
    /// saved on first blank and restored on wake.
    #[tokio::test]
    async fn nonzero_brightness_saved_and_restored_on_wake() {
        let fake = Arc::new({
            let f = single_display_vcp();
            f.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_POWER, Err("no".into()));
            f
        });
        let mut ctrl = DdcciController::with_ops(
            None,
            77, // config default — irrelevant; saved value wins
            BlankMode::BrightnessZero,
            Arc::clone(&fake) as Arc<dyn VcpOps>,
            &PanelLocks::new(),
        );
        ctrl.probe().await.unwrap();

        // Blank reads 55 → saves 55, sets to 0.
        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, Ok(55));
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, 0, Ok(()));
        fake.expect_get("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, Ok(0));
        ctrl.blank(BlankMode::BrightnessZero).await.unwrap();
        assert_eq!(
            ctrl.state.lock().unwrap().saved_brightness,
            Some(55),
            "nonzero pre-blank brightness must be saved"
        );

        // Wake restores saved 55.
        fake.expect_set("i2c-dev:56 DEL DELL U2723QE", VCP_BRIGHTNESS, 55, Ok(()));
        ctrl.wake().await.unwrap();

        let log = fake.take_call_log();
        assert!(
            log.iter()
                .any(|l| l.contains("set_vcp") && l.contains("0x10") && l.contains("55")),
            "wake must restore saved brightness 55: {log:?}"
        );
    }
}
