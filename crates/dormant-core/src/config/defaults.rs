//! Default configuration values — the single grep-stable source for every
//! tunable default in dormant.  Every const is a `pub const` with a doc comment
//! so that `dormantctl config-schema` and `rustdoc` both pick them up.
//!
//! [`schema`](super::schema) references these via `#[serde(default = "...")]`
//! function shims so that serde fills in the default when a key is absent.

use std::time::Duration;

/// Minimum time between attempts to reclaim a locked input.
pub const INPUT_LOCK_RETRY: Duration = Duration::from_secs(10);

/// Activity poll interval and idle threshold for input locks.
pub const INPUT_LOCK_ACTIVITY_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Time before the input lock MQTT worker tries to connect again.
pub const INPUT_LOCK_MQTT_RECONNECT_DELAY: Duration = Duration::from_secs(5);

/// How long the daemon waits after startup before beginning any blank/wake
/// actions (allows sensors to stabilise).
pub const STARTUP_HOLDOFF: Duration = Duration::from_secs(30);

/// How long a sensor can go without producing an event before it is considered
/// stale.  A stale sensor triggers the zone's [`UnavailablePolicy`].
///
/// [`UnavailablePolicy`]: crate::zone::UnavailablePolicy
pub const STALE_SENSOR_TIMEOUT: Duration = Duration::from_secs(300);

/// Debounce window that coalesces rapid config-file changes into a single
/// reload (editors often write-then-rename, producing several events).
pub const RELOAD_DEBOUNCE: Duration = Duration::from_millis(500);

/// Maximum time a generation swap waits for its old engine to drain queued
/// inputs before acknowledging the barrier.
pub const GENERATION_BARRIER_ACK_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a zone must stay present or absent before a rule acts (debounce).
pub const GRACE_PERIOD: Duration = Duration::from_secs(60);

/// Minimum time a display must stay blanked before it can be woken again.
pub const MIN_BLANK_TIME: Duration = Duration::from_secs(10);

/// Minimum time a display must stay awake before it can be blanked again.
pub const MIN_WAKE_TIME: Duration = Duration::from_secs(10);

/// How long to hold a display awake after a render-surface input wake when
/// every driving zone is vacant.  Zero disables the hold; the display re-enters
/// the normal grace path immediately on wake.  Default 120 s prevents the
/// blank → type → wake → re-blank loop described in issue #125.
pub const INPUT_WAKE_HOLD: Duration = Duration::from_secs(120);

/// Idle threshold for user-activity inhibitors — no keyboard/mouse events for
/// this long means the user is considered inactive.
pub const ACTIVITY_IDLE_THRESHOLD: Duration = Duration::from_secs(120);

/// By default, local input idle does not blank a display in an occupied zone.
pub const BLANK_WHEN_IDLE: bool = false;

/// How often to poll user-activity state while an activity inhibitor is active.
pub const ACTIVITY_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// Minimum interval between retries of a deferred blank when no controller is
/// eligible. The retry interval is the grace period. This floor applies when
/// the grace period is zero, so the retry does not run continuously.
pub const BLANK_DEFERRED_RETRY_MIN: Duration = Duration::from_secs(1);

/// Number of wake retries before escalating to the next controller or failing.
pub const WAKE_RETRIES: u32 = 3;

/// Backoff between the immediate wake attempt and the first retry.
pub const WAKE_RETRY_BACKOFF: Duration = Duration::from_secs(2);

/// Interval between successive wake retries after the initial backoff.
pub const WAKE_RETRY_INTERVAL: Duration = Duration::from_secs(60);

/// Give the panel two seconds to settle after DDC power-on. This delay is
/// outside the wake call, so it does not delay a successful wake.
pub const DDC_WAKE_SETTLE: Duration = Duration::from_secs(2);

/// Timeout for a single blank/wake command before the controller considers it
/// failed and moves to the next retry or escalation step.
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);

/// Brightness to restore when waking a display (1–100; 0 is rejected by
/// config validation to guarantee a lit panel on wake).
/// 80 is a sane daytime default that doesn't require per-display tuning.
pub const RESTORE_BRIGHTNESS: u8 = 80;

/// Backlight to restore on wake for Samsung IP Control G2 (`backlightControl`)
/// when the saved value is missing (daemon restart, reload, or first wake).
/// Scale 1–50 (the TV's panel-backlight range; 0 is rejected by config
/// validation). 50 is the max — the fail-safe-toward-screens-on doctrine
/// accepts a too-bright panel; a stuck-dim one is not acceptable.
pub const SAMSUNG_RESTORE_BACKLIGHT: u8 = 50;

/// Which idle source to use for the activity inhibitor (`"auto"` | `"wayland"` |
/// `"dbus"`). `"auto"` prefers Wayland when available, falling back to `DBus`.
pub const IDLE_SOURCE: &str = "auto";

/// Default log level for the daemon.
pub const LOG_LEVEL: &str = "info";

/// Default baud rate for USB-connected LD2410 mmWave radar modules.
pub const LD2410_BAUD: u32 = 256_000;

/// Default JSON-pointer field read from MQTT payloads.
pub const MQTT_FIELD: &str = "/occupancy";

/// Default payload literal that marks an MQTT availability (LWT) topic
/// "online" — the `Zigbee2MQTT`/Home-Assistant-MQTT convention.
pub const AVAILABILITY_PAYLOAD_ONLINE: &str = "online";

/// Default payload literal that marks an MQTT availability (LWT) topic
/// "offline" — the `Zigbee2MQTT`/Home-Assistant-MQTT convention.
pub const AVAILABILITY_PAYLOAD_OFFLINE: &str = "offline";

/// Default web-UI bind address — loopback only (operator tool).
pub const WEB_BIND_DEFAULT: std::net::IpAddr = std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

/// Whether the web UI's entity create/delete affordances are enabled by
/// default.
pub const ENTITY_CRUD_ENABLED: bool = true;

/// Whether the Samsung pairing wizard route is enabled by default.
pub const PAIRING_ENABLED: bool = true;

/// Whether the web UI's hook-edit affordance is enabled by default.
/// Defaults to `false` — no argv-writing form on an unauthenticated
/// loopback surface without explicit operator consent.
pub const HOOK_EDIT_ENABLED: bool = false;

/// Cadence for polling shared-display ownership state.
pub const COORDINATION_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Cadence for refreshing shared-display panel state (brightness/power) for
/// `DisplaySnapshot` cosmetics. Slower than [`COORDINATION_POLL_INTERVAL`]:
/// every state read is a per-transaction VCP ioctl that takes the NVIDIA i2c
/// driver's global `rwsem` in write mode — the residual compositor-stall
/// source on cached-fd nodes. Ownership arbitration (VCP `0x60`) still runs at
/// [`COORDINATION_POLL_INTERVAL`]; only panel-state cosmetics refresh here.
/// When the config key is absent, the effective cadence is
/// `max(COORDINATION_STATE_POLL_INTERVAL, poll_interval)` so the default is
/// never below the ownership-poll cadence; an explicit value is validated
/// `>= poll_interval` (see [`mod@super::validate`]).
pub const COORDINATION_STATE_POLL_INTERVAL: Duration = Duration::from_secs(30);

/// Number of consecutive agreeing "not mine" `0x60` readings required before
/// the cached ownership verdict flips `true → false`. Defends against
/// garbled reads from concurrent cross-machine DDC traffic on a shared panel
/// (issue #134): a single corrupted read should not blank a panel that's
/// still ours. Ownership **gain** (`false → true`) stays eager — waking on
/// a possibly-wrong "I own" read is idempotent and the next poll re-confirms.
/// Validated `>= 1` (a threshold of `0` would commit on no observation at
/// all) and `<= 10` (a defensive upper bound; production defaults are small).
pub const COORDINATION_LOSS_CONFIRMATIONS: u32 = 3;

/// Number of committed ownership transitions allowed inside
/// [`COORDINATION_FLAP_WINDOW`] before the panel becomes contested. A human
/// working a KVM makes only a few round-trips per minute: three round-trips in
/// five minutes stay below five transitions in any two-minute window. Live
/// standby readback data reaches six committed transitions per two-minute
/// window, so this limiter contains the burst without changing the floor.
pub const COORDINATION_FLAP_THRESHOLD: u32 = 5;

/// Sliding interval used with [`COORDINATION_FLAP_THRESHOLD`] to detect a
/// sustained ownership flap. Two minutes tolerates deliberate KVM use while
/// exposing the 6–10 second standby oscillation before it can churn the render
/// ladder for hours.
pub const COORDINATION_FLAP_WINDOW: Duration = Duration::from_secs(120);

/// Quiet time without a committed ownership transition before a contested
/// panel resumes normal ownership evaluation. The next observation is
/// intentionally evaluated separately so a stable local panel still observes
/// the configured debounce after the fault has settled.
pub const COORDINATION_FLAP_SETTLE: Duration = Duration::from_secs(60);

/// Number of consecutive failed shared-display input reads before the daemon
/// attempts an on-demand controller re-probe. A sustained transport failure
/// warrants healing; transient DDC contention does not.
pub const COORDINATION_REPROBE_FAILURE_THRESHOLD: u32 = 3;

/// Minimum interval between on-demand shared-display controller re-probes
/// after input-read failures. The delay prevents an unreachable panel from
/// turning the ownership poll into a re-probe storm.
pub const COORDINATION_REPROBE_INTERVAL: Duration = Duration::from_secs(30);

/// Hard cap for the exponential backoff applied after repeated failed
/// coordination re-probes. This is policy, not an operator knob: it bounds
/// recovery latency while preventing an unplugged display from causing a
/// re-probe storm indefinitely.
pub const COORDINATION_REPROBE_MAX_INTERVAL: Duration = Duration::from_secs(120);

/// Timeout for one shared-display hook action.
pub const HOOK_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum total time hooks may delay one display-switch operation.  The
/// 90-second ceiling leaves the IPC client's 120-second response budget room
/// for the input-source write and daemon scheduling while preventing a hook
/// sequence from wedging a switch indefinitely.
pub const HOOK_TOTAL_TIMEOUT: Duration = Duration::from_secs(90);

/// Default timeout for a single pairing-wizard attempt (validated to
/// `30s..=300s` — see [`mod@super::validate`]).
pub const PAIR_TIMEOUT: Duration = Duration::from_secs(120);

/// Whether activity-follow (automatic pull on local activity edges) is enabled.
pub const ACTIVITY_FOLLOW: bool = false;

/// Grace window after receiving a local arm before the pull is committed.
pub const ARM_AFTER: Duration = Duration::from_secs(7);

/// Minimum interval between successive activity-driven pulls.
pub const COOLDOWN: Duration = Duration::from_secs(3);

/// Default post-wake settle window for the doctor exercise's bounded
/// retry read (validated to `100ms..=30s` — see [`mod@super::validate`]).
/// When the exercise's first post-wake read is absent or still non-`On`,
/// it sleeps this long and performs exactly one more bounded retry read
/// before classifying the wake step — some panels need a moment after
/// the wake command returns before their readback reflects `On`.
pub const DOCTOR_WAKE_SETTLE: Duration = Duration::from_secs(3);

/// Default duration each screensaver source image is displayed (8 seconds).
pub const IMAGE_DURATION: Duration = Duration::from_secs(8);

/// Whether the screensaver overlay should play audio by default.
pub const SCREENSAVER_AUDIO: bool = false;

/// Make screen-size copies of oversized still images for screensaver playback.
pub const SCREENSAVER_PRESCALE_IMAGES: bool = true;

/// Default trigger for the screensaver overlay.
pub const SCREENSAVER_TRIGGER: &str = "vacancy";

/// Default temperature for wear-even playlist scoring.
pub const SCREENSAVER_WEAR_TEMPERATURE: f64 = 0.05;

/// Default bias toward cold regions for screensaver pixel shifting.
pub const SCREENSAVER_SHIFT_HEAT_BIAS: f64 = 0.25;

/// Default mpv cache size for screensaver playback (64 MiB).
/// Kept modest to avoid memory pressure on embedded / low-RAM hosts.
pub const MPV_CACHE_BYTES: u64 = 64 * 1024 * 1024;

/// Default crossfade duration when [`super::schema::ScreensaverConfig::transition`]
/// is `"crossfade"`.  One second reads as a deliberate transition without
/// dragging the playlist — measured crossfade cost is ≈0.9 ms/frame at
/// 3072×1728, so longer blends are essentially free at any sane display
/// resolution.
pub const TRANSITION_DURATION: Duration = Duration::from_secs(1);

/// `#[serde(default = "default_trigger")]` function shim — returns the default
/// trigger string for [`super::schema::ScreensaverConfig::trigger`].
#[must_use]
pub fn default_trigger() -> String {
    SCREENSAVER_TRIGGER.to_string()
}

// ── [wear] section defaults ─────────────────────────────────────────────────

/// Whether panel-wear tracking is enabled by default.
pub const WEAR_ENABLED: bool = true;

/// How often the wear tracker samples panel state for attribution.
pub const WEAR_SAMPLE_INTERVAL: Duration = Duration::from_secs(60);

/// How often the wear tracker persists its ledger to disk.
pub const WEAR_PERSIST_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// Timeout for a single panel-state read during wear sampling.
pub const WEAR_READ_TIMEOUT: Duration = Duration::from_secs(2);

/// Default number of rows in the wear-attribution grid.
pub const WEAR_GRID_ROWS: u16 = 9;

/// Default number of columns in the wear-attribution grid.
pub const WEAR_GRID_COLS: u16 = 16;

/// Default brightness fraction (0.0–1.0) assumed when the real brightness
/// can't be read from the panel.
pub const WEAR_FALLBACK_BRIGHTNESS: f64 = 0.5;

/// Default brightness fraction (0.0–1.0) attributed while the screensaver is
/// active.
pub const WEAR_SCREENSAVER_FACTOR: f64 = 0.35;

/// Minimum dwell before a blank/wake cycle counts as a "full" cycle rather
/// than a short cycle for wear-cycle-count heuristics.
pub const WEAR_SHORT_CYCLE_DWELL: Duration = Duration::from_secs(10 * 60);

/// Panel age (accumulated on-hours) after which wear advisories start
/// surfacing to the operator.
pub const WEAR_ADVISORY_AFTER: Duration = Duration::from_secs(96 * 60 * 60);

/// Whether active display sampling is enabled by default.
pub const WEAR_ACTIVE_SAMPLING_ENABLED: bool = false;

/// Default active-sampling stream mode.
pub const WEAR_ACTIVE_SAMPLING_STREAM_MODE: &str = "warm";

/// Timeout for an active-sampling capture.
pub const WEAR_ACTIVE_SAMPLING_CAPTURE_TIMEOUT: Duration = Duration::from_secs(2);

/// Consecutive capture failures before opening the circuit.
pub const WEAR_ACTIVE_SAMPLING_FAILURE_THRESHOLD: u32 = 5;

/// Time before an open active-sampling circuit is retried.
pub const WEAR_ACTIVE_SAMPLING_CIRCUIT_RESET_AFTER: Duration = Duration::from_secs(5 * 60);

/// Default compositor-output poll cadence for active sampling. Split from
/// the wire (per-tick) stream so the source-monitor side can tick at its own
/// keyer cadence; the active-sampling pipeline clamps it to the per-tick
/// bounds but the wearable-stream probe is allowed to drift a bit slower.
pub const WEAR_SOURCE_POLL_INTERVAL: Duration = Duration::from_secs(15);

/// Default `watched_apps` seed for the source gate — the minimal shipped
/// catalog of Tizen app ids the active-sampling gate probes for screen
/// ownership via `GET /api/v2/applications/<id>` on port 8001. Operators
/// should extend `[displays.<id>.sampling].watched_apps` for their installed
/// set; no current Tizen firmware exposes a reliable enumeration
/// endpoint, so a shipped seed plus a user-extensible list is the only
/// honest compromise (see issue #232). The list is intentionally
/// conservative — common streaming apps, no narrow-app guesses.
pub const WEAR_SAMPLING_DEFAULT_WATCHED_APPS: &[&str] = &[
    // Major streamers — observed via Home Assistant's samsungtv integration
    // community catalog and live-drilled against the operator's S90D.
    "111299001912",  // Netflix (Tizen app id, 2020+ firmware)
    "3201512006963", // YouTube
    "3201909017643", // Prime Video
    "3201906019443", // Disney+
    "3201612006753", // Apple TV
    "3201601007223", // Hulu
    "3201504001991", // Plex
    // Smart-home dashboards often launch fullscreen.
    "3201905017643", // SmartThings dashboard (best-effort)
];

// ── [notifications] section defaults ────────────────────────────────────────

/// Whether wake-failure notifications are enabled by default.
pub const NOTIFY_ENABLED: bool = true;

/// Number of consecutive wake-command failures before a notification fires.
pub const NOTIFY_WAKE_ATTEMPT_THRESHOLD: u64 = 3;

/// Minimum time between successive wake-failure notifications for the same
/// display.
pub const NOTIFY_COOLDOWN: Duration = Duration::from_secs(15 * 60);

/// Whether a recovery notification fires when a previously-failing display
/// wakes successfully again.
pub const NOTIFY_RECOVERY: bool = true;

// ── [watchdog] section defaults ─────────────────────────────────────────────

/// Whether last-known-good (LKG) config-generation tracking is enabled by
/// default.
pub const LKG_ENABLED: bool = true;

/// Whether a detected crash loop is allowed to trigger an automatic rollback
/// to the last-known-good generation by default.
pub const LKG_ROLLBACK_ENABLED: bool = true;

/// Default minimum uptime before a boot counts as stable for LKG purposes.
pub const LKG_STABILITY_WINDOW: Duration = Duration::from_secs(5 * 60);

// ── Screensaver pixel-shift defaults ────────────────────────────────────────

/// Default pixel-shift distance, in pixels, applied periodically while the
/// screensaver is active to reduce static-image burn-in risk.
pub const SHIFT_PX: u8 = 2;

/// Default interval between successive pixel shifts.
pub const SHIFT_INTERVAL: Duration = Duration::from_secs(120);

// ── [audio] section defaults ────────────────────────────────────────────────

/// How often the audio inhibitor polls `pw_dump_command` for the current
/// `PipeWire` graph state.
pub const AUDIO_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// Minimum continuous stream activity before the audio inhibitor asserts
/// inhibition (debounces transient blips; bypassed once at poller startup
/// for a stream already running when the daemon starts — see the audio
/// source's `startup_grace`).
pub const AUDIO_MIN_ACTIVE: Duration = Duration::from_secs(3);

/// `media.role` values that mean "this running stream is a call".
pub const AUDIO_CALL_ROLES: &[&str] = &["Communication"];

/// Default `pw-dump` invocation (resolved via `$PATH`); override via
/// `[audio].pw_dump_command` — the test/override seam.
pub const AUDIO_PW_DUMP_COMMAND: &str = "pw-dump";

// ── macOS idle-source defaults (additive; consumed by the CoreGraphics idle
// source landing in a later task — see [`super::schema::IdleSource::Macos`]) ──

/// Number of consecutive identical-looking idle polls before the macOS idle
/// source treats the reading as "frozen" (a stuck/non-updating
/// `CGEventSourceSecondsSinceLastEventType` read) rather than genuine
/// sustained idleness. Validated to `>= 2` — a threshold of 1 would flag the
/// very first poll as frozen, which is never a meaningful signal.
pub const MACOS_IDLE_FROZEN_POLLS: u32 = 3;

/// Upper sanity bound on a single macOS idle-time reading. Readings above
/// this are treated as bogus (clock jump, sleep/wake artifact) rather than
/// genuine idle duration — 24h comfortably exceeds any real interactive
/// idle window while still catching runaway/garbage values.
pub const MACOS_IDLE_SANITY_CAP: Duration = Duration::from_secs(24 * 60 * 60);

/// Grace window after daemon startup before the macOS idle source's readings
/// are trusted — mirrors [`STARTUP_HOLDOFF`]'s rationale but scoped to idle
/// detection specifically, since `CGEventSource` idle counters can report
/// stale/pre-launch values immediately after process start.
pub const MACOS_IDLE_STARTUP_GRACE: Duration = Duration::from_secs(15);

// ── [publish] section defaults (issue #105) ─────────────────────────────────

/// Default base topic for the optional state-publish feature. The full
/// availability topic is `{base_topic}/{instance_id}/availability` and
/// per-entity state is `{base_topic}/{instance_id}/<kind>/<id>/state`.
pub const PUBLISH_BASE_TOPIC: &str = "dormant";

/// Default Home Assistant MQTT discovery prefix. Matches the convention baked
/// into every standard HA-MQTT integration — operators expect a dolphin-safe
/// default that swaps cleanly for a custom path.
pub const PUBLISH_DISCOVERY_PREFIX: &str = "homeassistant";

/// Deterministic fallback for `publish.instance_id` when `$HOSTNAME` is
/// unset or empty (containers, minimal initramfs, Windows shells). The
/// resulting sanitized id is the literal string `"dormant"` per the
/// contract.
pub const PUBLISH_INSTANCE_ID_FALLBACK: &str = "dormant";

/// Whether the opt-in MQTT state-publish feature is enabled by default.
pub const PUBLISH_ENABLED: bool = false;

/// Default for [`super::schema::HookSlots::observed_gain_requires_presence`].
/// `true` so a panel hunting inputs overnight cannot wake downstream
/// consumers (USB KVM, notifications) until a driving zone is confirmed
/// present — preserves the fail-safe presence doctrine by treating
/// unavailable sensors as absent, not present.
pub const OBSERVED_GAIN_REQUIRES_PRESENCE: bool = true;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screensaver_defaults_to_vacancy_trigger() {
        assert_eq!(
            default_trigger(),
            "vacancy",
            "vacancy must start the screensaver by default"
        );
    }

    #[test]
    fn screensaver_cache_default_is_64_mib() {
        assert_eq!(
            MPV_CACHE_BYTES, 67_108_864,
            "the default media cache must be 64 MiB"
        );
    }
}
