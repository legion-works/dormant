//! I/O boundary traits: sensor sources feed [`crate::types::PresenceEvent`]s in,
//! display controllers and command sinks take blank/wake commands out.
//!
//! Everything in this module is a trait — implementations live in
//! `dormant-sensors` and `dormant-displays`; this crate only defines the
//! contract so that [`crate::rules::RulesEngine`] stays free of concrete I/O.

use std::any::Any;
use std::future::Future;
use std::pin::Pin;

use serde::{Deserialize, Serialize};

use crate::error::DormantError;
use crate::types::{BlankMode, CmdFailure, PresenceEvent, StageKind};

/// Stable error detail for controllers that cannot write VCP input-source
/// codes. Executors use this exact capability result to fall through a
/// mixed controller chain without treating unsupported hardware as an I/O
/// failure.
pub const INPUT_SOURCE_WRITE_UNSUPPORTED: &str = "E_DISPLAY_IO: unsupported input-source write";

/// A deferred wake check. `true` means the panel did not wake; an unreadable
/// panel must not request another wake.
pub type WakeVerification = Pin<Box<dyn Future<Output = bool> + Send>>;

/// Expected VCP `0x60` value after an input-source write.
///
/// Some panels acknowledge one source code but report a different alias for
/// the same physical input, so verification is defined independently of the
/// command code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputSourceReadback {
    /// The panel must report this exact input-source code.
    Exact(u8),
    /// The panel must report a source code other than this local code.
    DifferentFrom(u8),
}

/// An input-source command together with its semantic readback expectation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputSourceTarget {
    /// VCP `0x60` code sent to the panel.
    pub write_code: u8,
    /// Readback condition that verifies the command changed the panel.
    pub expected_readback: InputSourceReadback,
}

/// A coarse power state observed by [`PanelState`] readback.
///
/// Models the two values the control-path verification feature
/// (`dormantctl doctor --exercise`) cares about: was the panel *on* before
/// the test command, was it *off / standby* afterwards.  Controllers map
/// their native readback to these variants (DDC/CI VCP `0xD6`, Samsung REST
/// `PowerState`, …) — the enum is intentionally coarse so adding a new
/// readback source does not have to invent a new wire vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerState {
    /// Panel is powered on (DDC/CI VCP `0xD6` = `0x01`, Samsung `PowerState` = `"on"`).
    On,
    /// Panel is in standby / off (DDC/CI `0xD6` ∈ `0x02..=0x05`,
    /// Samsung `PowerState` = `"standby"`).
    Standby,
}

/// A point-in-time snapshot of what a display controller can observe about
/// the panel it drives.
///
/// Every field is `Option<…>` because not every controller exposes every
/// readback (DDC/CI has no backlight read in the `0x10..=0x50` range the
/// daemon uses; Samsung Tizen has no brightness read outside the
/// `BrightnessZero` path; command/kwin-dpms/ha-passthrough expose neither).
/// `PartialEq` is derived so the exercise handler can ask "did this change?"
/// by a direct comparison — no tolerance logic, no clamping; controllers
/// report in their own scale and the engine compares end-to-end.
///
/// Lives in the traits module so `DisplayController::read_state` /
/// `CommandSink::read_state` can name it without a cross-module import.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct PanelState {
    /// Current power state, if the controller can read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power: Option<PowerState>,
    /// Current brightness value, in the controller's native scale
    /// (DDC/CI `0x10` reports 0–100; Samsung port-1516 `backlightControl`
    /// reports 0–50).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brightness: Option<u16>,
}

/// A source of presence observations for one or more sensors (MQTT, Home
/// Assistant WebSocket, USB-serial radar, ...).
#[async_trait::async_trait]
pub trait SensorSource: Send {
    /// Stable identifier for this source, used in logs and error messages.
    fn source_id(&self) -> &str;

    /// Runs until `cancel` is triggered, pushing [`PresenceEvent`]s into `tx`.
    ///
    /// On internal failure (broker disconnect, USB unplug, ...) this method
    /// **must** emit [`crate::types::SensorState::Unavailable`] for all of its
    /// sensors before retrying or returning — fail-safe presence depends on
    /// unavailability being reported, never silently dropped.
    ///
    /// `ctl_tx` is the engine's control channel; sources that surface
    /// availability (LWT) edges use it to push
    /// [`crate::rules::ControlMsg::SensorAvailability`] for the rules engine
    /// to record. Sources without an availability concept may ignore it.
    async fn run(
        self: Box<Self>,
        tx: tokio::sync::mpsc::Sender<PresenceEvent>,
        ctl_tx: tokio::sync::mpsc::Sender<crate::rules::ControlMsg>,
        cancel: tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<()>;
}

/// A display controller: local (`KWin` DPMS, DDC/CI) or network (Samsung Tizen,
/// LG webOS, HA passthrough, arbitrary command).
///
/// `Any` is a supertrait so trait objects can be downcast to the concrete
/// controller type in tests (registry construction-path assertions) without
/// exposing test-only accessor methods on the trait itself. Every
/// `DisplayController` impl is `'static` by construction (concrete types
/// stored in `Box<dyn DisplayController>`), so `Any` is satisfied
/// automatically — no per-impl boilerplate required.
#[async_trait::async_trait]
pub trait DisplayController: Any + Send + Sync {
    /// Time of the last power-on write without an error, if known.
    fn last_power_on(&self) -> Option<tokio::time::Instant> {
        None
    }

    /// Literal name of this controller (grep-stable, matches config `type`).
    fn name(&self) -> &'static str;

    /// Blank modes this controller can execute.
    fn supported_modes(&self) -> Vec<BlankMode>;

    /// One-time startup probe (capability detection, reachability check).
    ///
    /// Default implementation does nothing and always succeeds.
    async fn probe(&mut self) -> Result<(), DormantError> {
        Ok(())
    }

    /// On-demand re-probe through `&self` — used by the executor when a
    /// command finds zero available controllers in the chain and attempts
    /// one bounded re-probe heal before failing (issue #114 / MUST 3).
    ///
    /// Controllers that use interior mutability (e.g. DDC/CI's lazy probe)
    /// should override this to re-run their probe logic.  The default
    /// implementation is a no-op — controllers with a one-shot `probe` that
    /// only needs `&mut self` and has no `&self`-accessible re-probe path
    /// correctly do nothing here.
    async fn reprobe(&self) -> Result<(), DormantError> {
        Ok(())
    }

    /// Whether the controller currently believes the display is reachable.
    async fn is_available(&self) -> bool;

    /// Blank the display using the given mode.
    async fn blank(&self, mode: BlankMode) -> Result<(), CmdFailure>;

    /// Wake the display.
    async fn wake(&self) -> Result<(), CmdFailure>;

    /// Wake the display without waiting for readback. If requested and
    /// supported, return a check for the executor to run after the panel settles.
    async fn wake_with_verification(
        &self,
        _request_verification: bool,
    ) -> Result<Option<WakeVerification>, CmdFailure> {
        self.wake().await.map(|()| None)
    }

    /// Read the current panel state — `power` and/or `brightness`, in the
    /// controller's native scale.
    ///
    /// Default returns `None` (the controller has no readback surface — the
    /// honest answer for `command`, `kwin-dpms`, `ha-passthrough`, and any
    /// future controller that only issues commands without observing the
    /// panel).  DDC/CI and Samsung Tizen override with concrete reads
    /// (VCP `0x10`/`0xD6`, REST `PowerState`, port-1516 backlight).
    ///
    /// Called by `dormantctl doctor --exercise` to confirm a blank/wake
    /// *actually moved the panel* — the systemic guard against the
    /// samsung stale-socket + port-1516 400s failure shape (command returned
    /// `Ok`, panel never changed).  When the result is `None` the exercise
    /// surfaces `Unconfirmable` rather than a fake `Confirmed`.
    async fn read_state(&self) -> Option<PanelState> {
        None
    }

    /// Read the current panel state at **sampler priority** — used by the
    /// periodic wear-tracking poll (spec §4.3), which must yield instantly
    /// to any in-flight or waiting command-path operation rather than make
    /// one wait.
    ///
    /// Default delegates to [`Self::read_state`] (command priority) — the
    /// honest answer for controllers with no DDC/CI-style bus contention to
    /// manage (samsung HTTP reads need no priority; `command`/`kwin-dpms`/
    /// `ha-passthrough` return `None` either way). Only [`crate::traits`]
    /// implementors backed by a shared physical bus (DDC/CI) need to
    /// override this with a genuinely lower-priority read.
    async fn read_state_sampled(&self) -> Option<PanelState> {
        self.read_state().await
    }

    /// Read the active input-source code at sampler priority.
    ///
    /// Default returns `Ok(None)`: this controller has no input-source
    /// readback. Unlike [`Self::read_state_sampled`], this preserves failed
    /// attempts as errors because coordination and doctor consumers must
    /// distinguish an unreadable panel from a skipped sampler transaction.
    ///
    /// # Errors
    ///
    /// Returns an error when a controller attempted the read but could not
    /// complete it, including when sampler priority yielded to a command.
    async fn read_input_source_sampled(&self) -> Result<Option<u8>, String> {
        Ok(None)
    }

    /// Read the active input-source code at command priority for an operator
    /// switch confirmation that must not yield to sampler traffic.
    async fn read_input_source(&self) -> Result<Option<u8>, String> {
        Ok(None)
    }

    /// Power on a standby panel before selecting its input. Never power it off.
    /// Returns `true` only when this controller issued a power-on command;
    /// controllers without a power-control surface return `false`.
    async fn ensure_powered_on(&self) -> Result<bool, String> {
        Ok(false)
    }

    /// Select the active input-source code.
    ///
    /// Controllers without an input-source write surface return the stable
    /// unsupported result so a composed controller chain can try its first
    /// capable member. DDC/CI implementations perform this as command-path
    /// work because it changes shared-panel ownership.
    async fn write_input_source(&self, _target: InputSourceTarget) -> Result<(), CmdFailure> {
        Err(CmdFailure {
            controller: self.name().to_string(),
            error: INPUT_SOURCE_WRITE_UNSUPPORTED.to_string(),
        })
    }

    /// Read the panel's cumulative usage-hours counter, if the controller
    /// exposes one (DDC/CI VCP `0xC0`).
    ///
    /// Default returns `None` — the honest answer for every controller
    /// that has no usage-hours readback. Used once, at ledger-creation
    /// time, to seed [`crate::wear::WearLedger::seeded_usage_hours`] for a
    /// panel that was not new when tracking started; never polled
    /// periodically, so no sampler-priority variant is needed.
    async fn read_usage_hours(&self) -> Option<u32> {
        None
    }

    /// Panel-derived local identity, if available.
    /// DDC/CI uses its bus-derived panel I/O lock key. Samsung uses
    /// `"samsung:<host>"`. Controllers without a panel identity use `None`.
    /// Use [`Self::wear_identity`] for wear history.
    fn panel_identity(&self) -> Option<String> {
        None
    }

    /// Identity for wear history, not the panel I/O lock key.
    /// Controllers without a serial-based identity keep their panel identity.
    fn wear_identity(&self) -> Option<String> {
        self.panel_identity()
    }

    /// Cross-machine claim identity for the shared-panel KVM-switch protocol
    /// (spec F5): a canonical `manufacturer:model[:serial]` string derived
    /// ONLY from EDID text fields — never the machine-local bus prefix that
    /// [`Self::panel_identity`] embeds (the i²c bus index differs across
    /// machines, so it cannot match a panel shared between them).
    ///
    /// Default returns `None` — the honest answer for every controller with
    /// no EDID-derived identity (`command`, `kwin-dpms`, `ha-passthrough`).
    /// `DdcciController` overrides with the value its `probe` derived from
    /// the matched display's EDID. Used by the claim broadcast to match the
    /// same physical panel across paired machines; an absent identity makes
    /// the display answer `Denied(identity_unavailable)` rather than match on
    /// a fabricated string.
    fn claim_identity(&self) -> Option<String> {
        None
    }
}

/// The narrow interface [`crate::rules::RulesEngine`] uses to issue commands to
/// a display, hiding controller selection, fallback, and retries behind one
/// per-display object composed by the daemon.
#[async_trait::async_trait]
pub trait CommandSink: Send + Sync {
    /// Time of the last power-on write without an error, if known.
    fn last_power_on(&self) -> Option<tokio::time::Instant> {
        None
    }

    /// Blank the display using the given mode.
    async fn blank(&self, mode: BlankMode) -> Result<(), CmdFailure>;

    /// Wake the display.
    async fn wake(&self) -> Result<(), CmdFailure>;

    /// One-shot wake: a single attempt through the controller chain, no retries,
    /// no exponential backoff.  Used by [`crate::rules::ControlMsg::EmergencyWake`]
    /// and the `dormantctl emergency-wake` direct-hardware fallback — the
    /// panic-recovery path that needs a fast, best-effort wake command out of
    /// the door.
    ///
    /// The default implementation delegates to [`Self::wake`] for compatibility
    /// with simple sink implementations (e.g. test doubles that don't model
    /// retries).  Production sinks should override with a bounded variant.
    async fn wake_once(&self) -> Result<(), CmdFailure> {
        self.wake().await
    }

    /// Per-controller health from the LAST blank/wake attempt (never
    /// re-probes).  Empty until the first attempt.
    fn controller_health(&self) -> Vec<crate::rules::ControllerHealth>;

    /// Read the current panel state through whichever controller in the
    /// chain can report it.
    ///
    /// Default returns `None` (the sink has no readback — every test double
    /// and every sink that does not compose controllers inherits this).
    /// The production executor (in `dormant-displays`) overrides this to
    /// walk the configured chain and surface the first non-`None` result,
    /// so the engine can ask the sink without knowing how many controllers
    /// sit behind it.  See [`DisplayController::read_state`] for the
    /// per-controller contract.
    async fn read_state(&self) -> Option<PanelState> {
        None
    }

    /// Read the current panel state at **sampler priority** — see
    /// [`DisplayController::read_state_sampled`] for the rationale.
    ///
    /// Default delegates to [`Self::read_state`], correct for any sink
    /// that does not compose a DDC/CI-backed controller chain. The
    /// production [`crate::traits::CommandSink`] implementation in
    /// `dormant-displays` (`DisplayExecutor`) overrides this with a
    /// chain-walk identical in shape to its `read_state` override, calling
    /// each controller's `read_state_sampled()` in turn — the trait
    /// default alone would silently drop sampler priority at this
    /// boundary, so that override is mandatory, not cosmetic.
    async fn read_state_sampled(&self) -> Option<PanelState> {
        self.read_state().await
    }

    /// Read the active input-source code through the controller chain at
    /// sampler priority.
    ///
    /// Default returns `Ok(None)`: this sink has no input-source readback.
    /// Production controller chains override it to distinguish absent
    /// readback from an attempted read that failed or yielded to a command.
    ///
    /// # Errors
    ///
    /// Returns an error when no controller read a code and the last
    /// controller that attempted the read failed.
    async fn read_input_source_sampled(&self) -> Result<Option<u8>, String> {
        Ok(None)
    }

    /// Read the active input-source code through the controller chain at
    /// command priority.
    async fn read_input_source(&self) -> Result<Option<u8>, String> {
        Ok(None)
    }

    /// Walk the display's power-control-capable controllers before switching
    /// input. An error means the check failed, not that switching must stop.
    async fn ensure_powered_on(&self) -> Result<bool, String> {
        Ok(false)
    }

    /// Re-probe the composed controller chain after sustained input-read
    /// failures. Sinks without a re-probeable hardware path retain the
    /// default unsupported result.
    ///
    /// # Errors
    ///
    /// Returns an error when the sink has no re-probeable controller or all
    /// controller re-probes fail.
    async fn reprobe(&self) -> Result<(), String> {
        Err("command sink does not support reprobe".to_string())
    }

    /// Select the active input-source code through the controller chain.
    ///
    /// Default returns the stable unsupported result because a bare command
    /// sink cannot advertise a writer.
    async fn write_input_source(&self, _target: InputSourceTarget) -> Result<(), CmdFailure> {
        Err(CmdFailure {
            controller: "command-sink".to_string(),
            error: INPUT_SOURCE_WRITE_UNSUPPORTED.to_string(),
        })
    }

    /// Read the panel's cumulative usage-hours counter through whichever
    /// controller in the chain can report it.
    ///
    /// Default returns `None`. Mirrors [`Self::read_state`]'s chain-walk
    /// contract; see [`DisplayController::read_usage_hours`] for the
    /// per-controller readback.
    async fn read_usage_hours(&self) -> Option<u32> {
        None
    }

    /// Read the panel-derived identity through whichever controller in the
    /// chain can report it — mirrors [`Self::read_state`]'s chain-walk
    /// contract; see [`DisplayController::panel_identity`] for the
    /// per-controller contract.
    ///
    /// Default returns `None`. The production [`crate::traits::CommandSink`]
    /// implementation in `dormant-displays` (`DisplayExecutor`) overrides
    /// this with a chain-walk identical in shape to `read_usage_hours`.
    fn panel_identity(&self) -> Option<String> {
        None
    }

    /// Read the wear identity through the controller chain.
    /// The default uses the panel identity.
    fn wear_identity(&self) -> Option<String> {
        self.panel_identity()
    }

    /// Read the cross-machine claim identity through whichever controller in
    /// the chain can report it — mirrors [`Self::panel_identity`]'s
    /// chain-walk contract; see [`DisplayController::claim_identity`] for
    /// the per-controller contract (spec F5).
    ///
    /// Default returns `None`. The production [`crate::traits::CommandSink`]
    /// implementation in `dormant-displays` (`DisplayExecutor`) overrides
    /// this with a chain-walk identical in shape to `panel_identity`.
    fn claim_identity(&self) -> Option<String> {
        None
    }
}

/// The narrow interface [`crate::rules::RulesEngine`] uses to show and tear
/// down render surfaces (layer-shell overlays) on a display.
///
/// Mirrors the [`CommandSink`] pattern: trait is defined in core, the real
/// implementation lives externally; the engine only names this trait, never
/// the implementation crate.
#[async_trait::async_trait]
pub trait RenderSink: Send + Sync {
    /// Return the construction failure while the render sink is unavailable.
    fn health_error(&self) -> Option<String> {
        None
    }

    /// Show a render surface for the given ladder stage.
    ///
    /// `r#gen` is a monotonically increasing generation counter for stale-
    /// detection; `idx` identifies the ladder rung; `kind` carries the stage
    /// type so the backend can choose the right surface (black overlay vs
    /// screensaver).
    async fn show(&self, r#gen: u64, idx: usize, kind: StageKind) -> Result<(), CmdFailure>;

    /// Tear down any active render surface on this display.
    ///
    /// Idempotent: calling `teardown` when no surface is up is a no-op.
    /// Infallible: the method has no failure mode — the engine always
    /// considers the surface gone after this call returns.
    async fn teardown(&self, r#gen: u64);

    /// Reassert the current render surface without altering content.
    ///
    /// Resets the input latch so the next real input event fires a wake
    /// edge. If no surface is currently shown, this is a no-op. The
    /// daemon calls this after rejecting a filtered `InputWake` to ensure
    /// an ignored device's input doesn't permanently consume the one-shot
    /// latch — the next genuine keyboard/mouse event must still be able
    /// to wake the panel.
    async fn show_current_overlay(&self) -> Result<(), CmdFailure>;
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// T5 test 1: a minimal `DisplayController` implementing only the
    /// methods that predate `read_state_sampled` / `read_usage_hours`
    /// still compiles and inherits honest defaults — proves both new
    /// methods are additive, not breaking, to every existing implementor.
    struct BareController;

    #[async_trait::async_trait]
    impl DisplayController for BareController {
        fn name(&self) -> &'static str {
            "bare"
        }

        fn supported_modes(&self) -> Vec<BlankMode> {
            Vec::new()
        }

        async fn is_available(&self) -> bool {
            true
        }

        async fn blank(&self, _mode: BlankMode) -> Result<(), CmdFailure> {
            Ok(())
        }

        async fn wake(&self) -> Result<(), CmdFailure> {
            Ok(())
        }
        // Deliberately no `read_state`, `read_state_sampled`, or
        // `read_usage_hours` override.
    }

    /// T5 test 1 (`CommandSink` half): mirrors `BareController` above.
    struct BareSink;

    #[async_trait::async_trait]
    impl CommandSink for BareSink {
        async fn blank(&self, _mode: BlankMode) -> Result<(), CmdFailure> {
            Ok(())
        }

        async fn wake(&self) -> Result<(), CmdFailure> {
            Ok(())
        }

        fn controller_health(&self) -> Vec<crate::rules::ControllerHealth> {
            Vec::new()
        }
        // Deliberately no `read_state`, `read_state_sampled`, or
        // `read_usage_hours` override.
    }

    #[tokio::test]
    async fn display_controller_new_methods_are_additive_with_honest_defaults() {
        let c = BareController;
        assert_eq!(c.read_state().await, None);
        assert_eq!(
            c.read_state_sampled().await,
            None,
            "default read_state_sampled must delegate to read_state"
        );
        assert_eq!(c.read_usage_hours().await, None);
        let error = c
            .write_input_source(InputSourceTarget {
                write_code: 0x12,
                expected_readback: InputSourceReadback::Exact(0x12),
            })
            .await
            .unwrap_err();
        assert_eq!(error.controller, "bare");
        assert_eq!(error.error, "E_DISPLAY_IO: unsupported input-source write");
        assert_eq!(
            c.panel_identity(),
            None,
            "default panel_identity must be honest None, not a fabricated identity"
        );
        assert_eq!(
            c.claim_identity(),
            None,
            "default claim_identity must be honest None, not a fabricated identity"
        );
    }

    #[tokio::test]
    async fn command_sink_new_methods_are_additive_with_honest_defaults() {
        let s = BareSink;
        assert_eq!(s.read_state().await, None);
        assert_eq!(
            s.read_state_sampled().await,
            None,
            "default read_state_sampled must delegate to read_state"
        );
        assert_eq!(s.read_usage_hours().await, None);
        assert!(s.reprobe().await.is_err());
        let error = s
            .write_input_source(InputSourceTarget {
                write_code: 0x12,
                expected_readback: InputSourceReadback::Exact(0x12),
            })
            .await
            .unwrap_err();
        assert_eq!(error.controller, "command-sink");
        assert_eq!(error.error, "E_DISPLAY_IO: unsupported input-source write");
        assert_eq!(
            s.panel_identity(),
            None,
            "default panel_identity must be honest None, not a fabricated identity"
        );
        assert_eq!(
            s.claim_identity(),
            None,
            "default claim_identity must be honest None, not a fabricated identity"
        );
    }

    /// F5: `claim_identity` is additive with an honest `None` default — a
    /// controller/sink that cannot derive an EDID identity must never
    /// fabricate one, or the cross-machine claim broadcast could match on an
    /// invented string. Mirrors the `panel_identity` default contract.
    #[tokio::test]
    async fn trait_defaults_do_not_fabricate_claim_identity() {
        assert_eq!(BareController.claim_identity(), None);
        assert_eq!(BareSink.claim_identity(), None);
    }
}
