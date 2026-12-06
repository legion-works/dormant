//! Configuration validation: unknown-key detection, cross-reference checks,
//! credential requirements, and coherence rules.
//!
//! ## Unknown-key strategy
//!
//! serde's `deny_unknown_fields` cannot drive Warn mode (it always errors).
//! Instead, the TOML file is first parsed as a [`toml::Value`] and walked
//! against a grep-stable known-key tree.  Unknown keys are collected; in Strict
//! mode the first one becomes an error, in Warn mode they become
//! [`Warning`](super::schema::Warning)s.
//! The value is then deserialized into [`Config`] without `deny_unknown_fields`.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use crate::types::{BlankMode, SensorId, StageKind};
use crate::zone::{ZoneEngine, ZoneSpec};

use super::defaults;
use super::schema::{
    Config, Credentials, DisplayConfig, DisplayScope, HookAction, ValidationError,
};
use crate::mqtt::parse_broker_url;

/// A single unknown-key finding from the TOML tree walk.
#[derive(Debug, Clone, PartialEq)]
pub struct UnknownKey {
    /// Dot-separated path from the document root.
    pub key_path: String,
    /// The unrecognized key name.
    pub detail: String,
}

/// Runtime facts used to refine claim-related configuration diagnostics.
///
/// The static configuration deliberately does not infer peer-store, evdev, or
/// post-probe identity state; callers provide the facts observed in their own
/// lifecycle phase instead.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaimValidationContext {
    /// Number of paired peers visible to the daemon.
    pub peer_count: usize,
    /// Whether at least one `/dev/input/event*` device is readable.
    pub readable_input_devices: bool,
    /// Controller types that can write an input-source value.
    pub controller_capabilities: HashSet<String>,
    /// Display ids with a post-probe claim identity.
    pub probed_claim_identities: HashSet<String>,
}

// ── Known-key tree ──────────────────────────────────────────────────────────────

/// Known TOML keys, organized by section depth, for unknown-key detection.
///
/// Each entry is a (`path_pattern`, `allowed_keys`) pair.
///
/// ## Grep-stable invariant
///
/// Every key name in this tree is a literal string — never `format!`-constructed,
/// never macro-generated.  A `grep` for a config key across the codebase will
/// land here.
static KNOWN_KEYS: &[(&str, &[&str])] = &[
    // ── Top-level ───────────────────────────────────────────────────────────
    (
        "",
        &[
            "config_version",
            "daemon",
            "sensors",
            "zones",
            "displays",
            "rules",
            "wear",
            "notifications",
            "watchdog",
            "audio",
            "coordination",
            "keymap",
            "input_filter",
            "publish",
        ],
    ),
    (
        "coordination",
        &[
            "poll_interval",
            "state_poll_interval",
            "loss_confirmations",
            "flap_threshold",
            "flap_window",
            "flap_settle",
            "reprobe_failure_threshold",
            "reprobe_interval",
            "activity_follow",
            "arm_after",
            "cooldown",
            "input_lock_retry",
        ],
    ),
    ("keymap", &["claim_hotkey"]),
    ("input_filter", &["ignore_devices"]),
    // ── publish ────────────────────────────────────────────────────────────
    (
        "publish",
        &[
            "enabled",
            "broker_url",
            "base_topic",
            "discovery_prefix",
            "instance_id",
        ],
    ),
    // ── audio ───────────────────────────────────────────────────────────────
    (
        "audio",
        &[
            "poll_interval",
            "min_active",
            "call_roles",
            "playback_roles",
            "capture_is_call",
            "pw_dump_command",
        ],
    ),
    // ── watchdog ────────────────────────────────────────────────────────────
    (
        "watchdog",
        &["lkg_enabled", "lkg_rollback_enabled", "stability_window"],
    ),
    // ── wear ────────────────────────────────────────────────────────────────
    (
        "wear",
        &[
            "enabled",
            "sample_interval",
            "persist_interval",
            "read_timeout",
            "grid_rows",
            "grid_cols",
            "fallback_brightness",
            "screensaver_factor",
            "short_cycle_dwell",
            "advisory_after",
            "active_sampling",
        ],
    ),
    (
        "wear.active_sampling",
        &[
            "enabled",
            "sampled_display",
            "sampled_displays",
            "stream_mode",
            "capture_timeout",
            "failure_threshold",
            "circuit_reset_after",
        ],
    ),
    // ── notifications ──────────────────────────────────────────────────────
    (
        "notifications",
        &[
            "enabled",
            "wake_attempt_threshold",
            "cooldown",
            "notify_recovery",
        ],
    ),
    // ── daemon ──────────────────────────────────────────────────────────────
    (
        "daemon",
        &[
            "startup_holdoff",
            "stale_sensor_timeout",
            "log_level",
            "socket_path",
            "idle_time_unit",
            "idle_source",
            "reload_debounce",
            "generation_barrier_ack_timeout",
            "web_port",
            "web_bind",
            "web_allow_nonloopback",
            "entity_crud_enabled",
            "pairing_enabled",
            "pair_timeout",
            "hook_edit_enabled",
            "doctor_wake_settle",
            "ddc_wake_settle",
            "macos_idle_frozen_polls",
            "macos_idle_sanity_cap",
            "macos_idle_startup_grace",
        ],
    ),
    // ── sensors.<id> ───────────────────────────────────────────────────────
    (
        "sensors.",
        &[
            "type",
            "kind",
            "hold_time",
            "stale_timeout",
            // mqtt
            "broker_url",
            "topic",
            "field",
            "payload_on",
            "payload_off",
            "availability_topic",
            "availability_payload_online",
            "availability_payload_offline",
            // ha
            "url",
            "entity",
            // usb-ld2410
            "port",
            "baud",
        ],
    ),
    // ── zones.<id> ─────────────────────────────────────────────────────────
    (
        "zones.",
        &[
            "mode",
            "members",
            "quorum",
            "threshold",
            "weights",
            "unavailable_policy",
        ],
    ),
    // ── zones.<id>.weights.<member> ─ (leaf, no sub-keys to check)
    // ── displays.<id> ──────────────────────────────────────────────────────
    (
        "displays.",
        &[
            "controllers",
            "scope",
            "shared_input_code",
            "shared_input_write_code",
            "shared_peer_input_code",
            "shared_peer_input_write_code",
            "input_lock",
            "input_lock_topic",
            "blank_mode",
            "degraded_mode",
            "ladder",
            "screensaver",
            "output",
            "ddc_display",
            "host",
            "wol_mac",
            "blank_command",
            "wake_command",
            "modes",
            "ha_url",
            "blank_service",
            "blank_data",
            "wake_service",
            "wake_data",
            "command_timeout",
            "restore_brightness",
            "samsung_restore_backlight",
            "treat_unreachable_as_blanked",
            "panel_type",
            "power_off_opt_in",
            "compositor_output",
            "output_panel",
            "sampling",
            "hooks",
        ],
    ),
    // ── rules.<id> ─────────────────────────────────────────────────────────
    (
        "rules.",
        &[
            "zone",
            "displays",
            "grace_period",
            "min_blank_time",
            "min_wake_time",
            "inhibitors",
            "activity_idle_threshold",
            "blank_when_idle",
            "activity_poll_interval",
            "wake_retries",
            "wake_retry_backoff",
            "wake_retry_interval",
            "input_wake_hold",
        ],
    ),
    // ── displays.<id>.ladder (array-of-tables entries) ─────────────────────
    ("displays..ladder", &["kind", "dwell"]),
    (
        "displays..hooks",
        &[
            "timeout",
            "before_release",
            "after_release",
            "before_acquire",
            "after_acquire",
            "on_observed_loss",
            "on_observed_gain",
            "on_wake",
            "observed_gain_requires_presence",
        ],
    ),
    (
        "displays..hooks.before_release",
        &[
            "command",
            "mqtt",
            "timeout",
            "blocking",
            "abort_on_failure",
            "skip_if_display_awake",
        ],
    ),
    (
        "displays..hooks.after_release",
        &[
            "command",
            "mqtt",
            "timeout",
            "blocking",
            "abort_on_failure",
            "skip_if_display_awake",
        ],
    ),
    (
        "displays..hooks.before_acquire",
        &[
            "command",
            "mqtt",
            "timeout",
            "blocking",
            "abort_on_failure",
            "skip_if_display_awake",
        ],
    ),
    (
        "displays..hooks.after_acquire",
        &[
            "command",
            "mqtt",
            "timeout",
            "blocking",
            "abort_on_failure",
            "skip_if_display_awake",
        ],
    ),
    (
        "displays..hooks.on_observed_loss",
        &[
            "command",
            "mqtt",
            "timeout",
            "blocking",
            "abort_on_failure",
            "skip_if_display_awake",
        ],
    ),
    (
        "displays..hooks.on_observed_gain",
        &[
            "command",
            "mqtt",
            "timeout",
            "blocking",
            "abort_on_failure",
            "skip_if_display_awake",
        ],
    ),
    (
        "displays..hooks.on_wake",
        &[
            "command",
            "mqtt",
            "timeout",
            "blocking",
            "abort_on_failure",
            "skip_if_display_awake",
        ],
    ),
    ("displays..hooks.before_release.mqtt", &["topic", "payload"]),
    ("displays..hooks.after_release.mqtt", &["topic", "payload"]),
    ("displays..hooks.before_acquire.mqtt", &["topic", "payload"]),
    ("displays..hooks.after_acquire.mqtt", &["topic", "payload"]),
    (
        "displays..hooks.on_observed_loss.mqtt",
        &["topic", "payload"],
    ),
    (
        "displays..hooks.on_observed_gain.mqtt",
        &["topic", "payload"],
    ),
    ("displays..hooks.on_wake.mqtt", &["topic", "payload"]),
    (
        "displays..sampling",
        &[
            "expected_source",
            "source_poll_interval",
            "stream_mode",
            "watched_apps",
        ],
    ),
    // ── displays.<id>.screensaver ─────────────────────────────────────────
    (
        "displays..screensaver",
        &[
            "trigger",
            "audio",
            "source",
            "scale_mode",
            "transition",
            "transition_duration",
            "shift_px",
            "shift_interval",
            "wear_temperature",
            "shift_heat_bias",
        ],
    ),
    // ── displays.<id>.screensaver.source (array-of-tables entries) ────────
    (
        "displays..screensaver.source",
        &[
            "path",
            "urls",
            "recurse",
            "shuffle",
            "order",
            "wear_tag",
            "image_duration",
        ],
    ),
];

/// Walk the TOML value tree and collect every key that doesn't match the known
/// key set.
#[must_use]
pub fn collect_unknown_keys(value: &toml::Value) -> Vec<UnknownKey> {
    let mut results = Vec::new();
    walk_toml(value, &mut Vec::new(), &mut results);
    results
}

// ── Semantic warning collectors ─────────────────────────────────────────────────────────────
//
// Semantic warnings describe a config that is technically valid (no
// `ValidationError`) but carries a known operational hazard the operator
// should see at load time. They flow through `load_config_from_str` so
// both `Strictness::Strict` and `Strictness::Warn` surface them; the only
// path that hard-fails on them is the operator's decision to keep the
// config as-is.
//
// Each collector is a pure, un-gated function that takes `&Config` and
// returns `Vec<Warning>`. The current collector targets the macOS shared-
// DDC/CI power-off hazard (issue #126); later hazards land here as
// additional sibling collectors.

/// True when the given display is wired into the macOS shared-DDC/CI
/// power-off hazard topology: scope = "shared", first controller = "ddcci",
/// and the primary blank mode resolves to [`BlankMode::PowerOff`]. The
/// `power_off_opt_in` field is the operator's acknowledgement — callers
/// that want the topology irrespective of opt-in can call this directly;
/// the [`collect_macos_power_off_warnings`] wrapper excludes opt-in'd
/// displays so the warning fires only when acknowledgement is missing.
#[must_use]
pub fn is_macos_power_off_hazard(dc: &DisplayConfig) -> bool {
    if !matches!(dc.scope, DisplayScope::Shared) {
        return false;
    }
    // FIRST controller in the chain — a ddcci further down only fires
    // after a softer primary mode has been tried, which already failed on
    // a normal blank first. The hazard depends on ddcci delivering the
    // blank.
    if dc.controllers.first().map(String::as_str) != Some("ddcci") {
        return false;
    }
    // Resolve the effective primary mode through the same logic the
    // executor uses (ladder beats blank_mode; first Controller stage wins;
    // render-only ladders fall back to PowerOff as a sentinel that would
    // never actually run).
    matches!(dc.primary_blank_mode(), BlankMode::PowerOff)
}

/// Semantic warning collector for the macOS shared-DDC/CI power-off
/// hazard (issue #126). One [`Warning`](super::schema::Warning) per display that matches the
/// hazard topology and has NOT been acknowledged via
/// [`DisplayConfig::power_off_opt_in`].
///
/// `target_is_macos` gates the entire collector: a Linux daemon must not
/// surface a "macOS DDC/CI topology" warning for a hazard that does not
/// exist on its host (the USB-C link drop is a macOS-specific phenomenon,
/// not a general DDC/CI failure mode). The pure topology classifier
/// [`is_macos_power_off_hazard`] stays un-gated so it can be reused by
/// the web-UI hazard checkbox regardless of host — only the warning
/// emission is platform-scoped.
///
/// Callers typically pass `cfg!(target_os = "macos")` (compile-time host
/// check); tests pass `true` explicitly so the hazard branch is exercised
/// on every CI host and one negative test passes `false` to verify the
/// platform gate.
#[must_use]
pub fn collect_macos_power_off_warnings(
    cfg: &Config,
    target_is_macos: bool,
) -> Vec<super::schema::Warning> {
    if !target_is_macos {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (display_id, dc) in &cfg.displays {
        if !is_macos_power_off_hazard(dc) {
            continue;
        }
        if dc.power_off_opt_in {
            continue;
        }
        out.push(super::schema::Warning {
            key_path: format!("displays.{display_id}.power_off_opt_in"),
            message: "power_off on this shared macOS DDC/CI topology can be unrecoverable: USB-C link and hub may drop; set power_off_opt_in = true only after testing physical recovery".into(),
        });
    }
    out
}

/// Warn when active sampling remains enabled while the global wear tracker is off.
#[must_use]
pub fn collect_active_sampling_warnings(cfg: &Config) -> Vec<super::schema::Warning> {
    if cfg.wear.active_sampling.enabled && !cfg.wear.enabled {
        vec![super::schema::Warning {
            key_path: "wear.active_sampling".into(),
            message:
                "wear.enabled is false; active sampling is suspended until wear tracking is enabled"
                    .into(),
        }]
    } else {
        Vec::new()
    }
}

/// Recursively walk a TOML value, reporting unknown keys.
fn walk_toml<'a>(value: &'a toml::Value, path: &mut Vec<&'a str>, results: &mut Vec<UnknownKey>) {
    let toml::Value::Table(table) = value else {
        return;
    };

    let allowed = known_keys_for_path(path);
    let dynamic_keys = is_collection_level(path) || is_weights_level(path);

    for (key, val) in table {
        path.push(key);
        if !dynamic_keys && !allowed.is_empty() && !allowed.contains(&key.as_str()) {
            results.push(UnknownKey {
                key_path: path.join("."),
                detail: key.clone(),
            });
        }

        // Recurse into sub-tables (but not arrays or scalar values).
        // Skip passthrough data fields (blank_data, wake_data) — their
        // children are arbitrary TOML that should not be checked against the
        // known-key set.
        if dynamic_keys || (val.is_table() && !is_passthrough_data_key(key)) {
            walk_toml(val, path, results);
        }

        // Recurse into array-of-tables entries (e.g. [[displays.d.ladder]]
        // and [[displays.d.screensaver.source]]).  Scalar arrays produce
        // non-Table elements which are skipped at the top of walk_toml, so
        // this is safe for all array values.
        if !dynamic_keys && let toml::Value::Array(arr) = val {
            for item in arr {
                walk_toml(item, path, results);
            }
        }
        path.pop();
    }
}

/// An empty pattern segment matches one ID, which can contain dots.
fn known_keys_for_path(path: &[&str]) -> &'static [&'static str] {
    KNOWN_KEYS
        .iter()
        .find_map(|(pattern, keys)| {
            let mut remaining = path.iter();
            let matches = pattern
                .split('.')
                .filter(|_| !pattern.is_empty())
                .all(|expected| {
                    remaining
                        .next()
                        .is_some_and(|segment| expected.is_empty() || expected == *segment)
                });
            (matches && remaining.next().is_none()).then_some(*keys)
        })
        .unwrap_or_default()
}

/// Is this path at a collection level where keys are dynamic ids?
///
/// The root path (`""`) is NOT a collection level — root keys must be checked
/// against the top-level known set.  Only `sensors`, `zones`, `displays`, and
/// `rules` have dynamic child keys.
fn is_collection_level(path: &[&str]) -> bool {
    matches!(path, ["sensors" | "zones" | "displays" | "rules"])
}

// ── Structural reserved names (P1/P10 single source of truth) ──────────────

/// The single source of truth for every structurally-special TOML key/id
/// name in the schema. The three predicates below (`is_weights_level`,
/// `is_array_of_tables_parent`, `is_passthrough_data_key`) each consume a
/// PER-PREDICATE subset const derived from names in this list — never one
/// shared/blanket loop (P10) — because their match semantics differ
/// (suffix-with-dot vs. exact equality) and a uniform loop would silently
/// broaden `is_passthrough_data_key` from exact-key equality into a suffix
/// match, opening a config-smuggling surface.
///
/// Drift-proofing: `dormant_web`'s `RESERVED_ENTITY_IDS` cross-check
/// (`config_patch.rs`, Task 2) asserts `RESERVED_ENTITY_IDS ⊇
/// STRUCTURAL_RESERVED_NAMES` against this REAL symbol (re-exported via
/// `config/mod.rs`). Within this crate, each predicate's own subset const is
/// pinned ⊆ `STRUCTURAL_RESERVED_NAMES` by an enumerated-by-name test in this
/// module's test suite (`predicate_name_subsets_are_reserved` and friends) —
/// a genuinely NEW 7th predicate needs its own enumerated test line added at
/// write time; this is not automatic/reflective discovery.
pub const STRUCTURAL_RESERVED_NAMES: &[&str] =
    &["weights", "source", "ladder", "blank_data", "wake_data"];

/// Suffix-matched name subset of [`STRUCTURAL_RESERVED_NAMES`] consumed by
/// [`is_weights_level`] — only `"weights"`.
const WEIGHTS_LEVEL_NAMES: &[&str] = &["weights"];

/// Is this path at a weights sub-table where keys are dynamic member ids?
fn is_weights_level(path: &[&str]) -> bool {
    matches!(path, [_, .., last] if WEIGHTS_LEVEL_NAMES.contains(last))
}

/// Exact-equality name subset of [`STRUCTURAL_RESERVED_NAMES`] consumed by
/// [`is_passthrough_data_key`] — only `"blank_data"`/`"wake_data"`.
const PASSTHROUGH_DATA_KEY_NAMES: &[&str] = &["blank_data", "wake_data"];

/// Is this a passthrough data key whose children are arbitrary TOML that
/// should not be checked against the known-key set?
///
/// EXACT equality, not a suffix match — `"blank_data_extra"` must NOT match
/// (P10 — a suffix loop here would widen the passthrough surface).
fn is_passthrough_data_key(key: &str) -> bool {
    PASSTHROUGH_DATA_KEY_NAMES.contains(&key)
}

// ── Cross-reference validation ─────────────────────────────────────────────────

/// Known inhibitor names.
///
/// Composed from the single-definition-site consts in [`crate::rules`] (F7 —
/// avoids a third independent string copy of the audio/call literals
/// alongside `InhibitorKind::from_config`). `"manual-pause"` stays a local
/// literal: it is accepted-but-unwired (validated here, never mapped by
/// [`crate::rules::InhibitorKind::from_config`]).
pub(crate) const VALID_INHIBITORS: &[&str] = &[
    crate::rules::INHIBITOR_USER_ACTIVITY,
    crate::rules::INHIBITOR_AUDIO_PLAYBACK,
    crate::rules::INHIBITOR_CALL,
    "manual-pause",
];

/// Run all cross-reference checks on a loaded configuration.
///
/// `capabilities` maps controller name → supported [`BlankMode`]s.
/// For `"command"` and `"ha-passthrough"` controllers this map is always empty;
/// the display's `modes` list serves as its capability set.
///
/// `creds` is the loaded credentials file (or an empty default).
#[must_use]
#[allow(clippy::implicit_hasher)] // the concrete hasher type is fine for a config API
pub fn validate(
    cfg: &Config,
    capabilities: &HashMap<String, Vec<BlankMode>>,
    creds: &Credentials,
) -> Vec<ValidationError> {
    validate_with_input_source_readers(cfg, capabilities, &HashSet::new(), creds)
}

/// Run all cross-reference checks using the controller types that can read an
/// active-input VCP for shared-display ownership.
#[must_use]
#[allow(clippy::implicit_hasher)]
pub fn validate_with_input_source_readers(
    cfg: &Config,
    capabilities: &HashMap<String, Vec<BlankMode>>,
    input_source_readers: &HashSet<String>,
    creds: &Credentials,
) -> Vec<ValidationError> {
    let mut errors: Vec<ValidationError> = Vec::new();

    validate_entity_ids(cfg, &mut errors);

    // Build the sensor inventory from config keys.
    let sensor_inventory: Vec<SensorId> = cfg.sensors.keys().map(|k| SensorId(k.clone())).collect();
    let sensor_set: HashSet<&str> = cfg.sensors.keys().map(String::as_str).collect();
    let zone_names: HashSet<&str> = cfg.zones.keys().map(String::as_str).collect();

    if creds.ha_token.is_none() {
        for (sensor_id, sensor) in &cfg.sensors {
            if matches!(sensor, super::schema::SensorConfig::Ha(_)) {
                errors.push(ValidationError {
                    what: "missing credential".into(),
                    detail: format!("sensor '{sensor_id}' uses ha but no ha_token is configured"),
                });
            }
        }
    }

    // A held presence state must remain believable for its entire hold. Once
    // the stale timeout wins, the sweeper marks the sensor unavailable and
    // the pending absence hold is discarded.
    for (sensor_id, sensor) in &cfg.sensors {
        let Some(hold_time) = sensor.hold_time() else {
            continue;
        };
        let stale_timeout = sensor
            .stale_timeout()
            .unwrap_or(cfg.daemon.stale_sensor_timeout);
        if hold_time > stale_timeout {
            errors.push(ValidationError {
                what: crate::error::E_CONFIG_INVALID.into(),
                detail: format!(
                    "sensor '{sensor_id}' hold_time {hold_time:?} exceeds effective stale_timeout {stale_timeout:?}; lower hold_time or raise stale_timeout"
                ),
            });
        }
    }

    // ── Zone validation ─────────────────────────────────────────────────
    validate_zones(
        cfg,
        &sensor_set,
        &zone_names,
        &sensor_inventory,
        &mut errors,
    );

    // ── Display validation ───────────────────────────────────────────────
    for (display_id, dc) in &cfg.displays {
        validate_display_with_input_source_readers(
            display_id,
            dc,
            capabilities,
            input_source_readers,
            creds,
            cfg.sensors
                .values()
                .any(|sensor| matches!(sensor, crate::config::SensorConfig::Mqtt(_)))
                || cfg
                    .publish
                    .broker_url
                    .as_ref()
                    .is_some_and(|url| !url.trim().is_empty()),
            &mut errors,
        );
    }
    // ── Rule validation ──────────────────────────────────────────────────
    for (rule_id, rc) in &cfg.rules {
        validate_rule(rule_id, rc, &zone_names, &cfg.displays, &mut errors);
    }

    // ── Cross-reference: ladder on rule-less display ───────────────────
    // A ladder is an auto-escalation sequence that needs a rule to drive
    // it — it could never fire without one.  A rule-less display with
    // just blank_mode is fine (manual-only control).
    let ruled: HashSet<&str> = cfg
        .rules
        .values()
        .flat_map(|r| r.displays.iter().map(String::as_str))
        .collect();
    for (display_id, dc) in &cfg.displays {
        if !dc.ladder.is_empty() && !ruled.contains(display_id.as_str()) {
            errors.push(ValidationError {
                what: "E_CONFIG_INVALID".into(),
                detail: format!(
                    "display '{display_id}' has a ladder but is in no rule; a ladder is an \
                     auto-escalation that needs a rule to drive it — use blank_mode for \
                     manual-only control, or add a rule"
                ),
            });
        }
    }

    // ── Cross-field web-UI validation ───────────────────────────────────
    if !cfg.daemon.web_bind.is_loopback() && !cfg.daemon.web_allow_nonloopback {
        errors.push(ValidationError {
            what: "E_CONFIG_INVALID".into(),
            detail: format!(
                "web_bind {} is non-loopback; set web_allow_nonloopback = true to allow (widens unauthenticated surface)",
                cfg.daemon.web_bind
            ),
        });
    }

    // ── [daemon] validation ──────────────────────────────────────────────
    validate_daemon(cfg, &mut errors);

    // ── [wear] validation ────────────────────────────────────────────────
    validate_wear(cfg, &mut errors);

    // ── [notifications] validation ────────────────────────────────────────
    validate_notifications(cfg, &mut errors);

    // ── [watchdog] validation ───────────────────────────────────────────
    validate_watchdog(cfg, &mut errors);
    // ── [audio] validation ──────────────────────────────────────────────
    validate_audio(cfg, &mut errors);
    validate_coordination(cfg, &mut errors);

    validate_publish(cfg, creds, &mut errors);

    // ── [sensors.<id>] mqtt availability validation ─────────────────────
    validate_sensors(cfg, &mut errors);

    errors
}

fn validate_entity_ids(cfg: &Config, errors: &mut Vec<ValidationError>) {
    for (kind, id) in cfg
        .sensors
        .keys()
        .map(|id| ("sensor", id))
        .chain(cfg.displays.keys().map(|id| ("display", id)))
    {
        if ARRAY_OF_TABLES_PARENT_NAMES.contains(&id.as_str()) {
            errors.push(ValidationError {
                what: crate::error::E_CONFIG_INVALID.into(),
                detail: format!("{kind} '{id}' uses a reserved config key as its ID"),
            });
        }
    }
}

/// `Zigbee2MQTT` convention: `<topic>/availability`.
///
/// This is a local reimplementation of
/// `dormant_sensors::mqtt::availability_topic` — the `dormant-sensors` crate
/// depends on `dormant-core`, not the other way around, so the derivation
/// string form is duplicated here for validation purposes. Keep in sync with
/// the original in `crates/dormant-sensors/src/mqtt.rs`.
fn derive_availability_topic(topic: &str) -> String {
    format!("{topic}/availability")
}

/// Validate the `mqtt`-variant entries of `[sensors.<id>]`: per-sensor
/// literal/topic sanity, and per-broker cross-sensor coherence (an
/// availability topic must not collide with a state topic on the same
/// broker, and sensors sharing one availability topic on the same broker
/// must agree on the online/offline literal pair).
///
/// Broker grouping is reimplemented locally (over `SensorConfig::Mqtt`
/// variants) rather than reusing the `dormant-sensors` registry grouping,
/// for the same crate-layering reason as [`derive_availability_topic`].
fn validate_sensors(cfg: &Config, errors: &mut Vec<ValidationError>) {
    use super::schema::MqttSensorCfg;

    let mut by_broker: HashMap<&str, Vec<(&str, &MqttSensorCfg)>> = HashMap::new();

    for (sensor_id, sc) in &cfg.sensors {
        let super::schema::SensorConfig::Mqtt(m) = sc else {
            continue;
        };

        // ── Per-sensor checks ────────────────────────────────────────────
        if let Some(topic) = &m.availability_topic
            && topic.is_empty()
        {
            errors.push(ValidationError {
                what: crate::error::E_CONFIG_INVALID.into(),
                detail: format!("sensor '{sensor_id}' availability_topic is set but empty"),
            });
        }
        if m.availability_payload_online.is_empty() {
            errors.push(ValidationError {
                what: crate::error::E_CONFIG_INVALID.into(),
                detail: format!(
                    "sensor '{sensor_id}' availability_payload_online must be non-empty"
                ),
            });
        }
        if m.availability_payload_offline.is_empty() {
            errors.push(ValidationError {
                what: crate::error::E_CONFIG_INVALID.into(),
                detail: format!(
                    "sensor '{sensor_id}' availability_payload_offline must be non-empty"
                ),
            });
        }
        if m.availability_payload_online == m.availability_payload_offline {
            errors.push(ValidationError {
                what: crate::error::E_CONFIG_INVALID.into(),
                detail: format!(
                    "sensor '{sensor_id}' availability_payload_online and \
                     availability_payload_offline must differ (both are '{}')",
                    m.availability_payload_online
                ),
            });
        }

        by_broker
            .entry(m.broker_url.as_str())
            .or_default()
            .push((sensor_id.as_str(), m));
    }

    // ── Per-broker cross-sensor checks ──────────────────────────────────
    for (broker, sensors) in &by_broker {
        let state_topics: HashSet<&str> = sensors.iter().map(|(_, m)| m.topic.as_str()).collect();

        // Resolved availability topic -> [(sensor_id, online, offline)].
        let mut avail_map: HashMap<String, Vec<(&str, &str, &str)>> = HashMap::new();

        for (sensor_id, m) in sensors {
            let resolved = m
                .availability_topic
                .clone()
                .unwrap_or_else(|| derive_availability_topic(&m.topic));

            if state_topics.contains(resolved.as_str()) {
                errors.push(ValidationError {
                    what: crate::error::E_CONFIG_INVALID.into(),
                    detail: format!(
                        "sensor '{sensor_id}' availability_topic '{resolved}' collides with \
                         a state topic on broker '{broker}'"
                    ),
                });
            }

            avail_map.entry(resolved).or_default().push((
                sensor_id,
                m.availability_payload_online.as_str(),
                m.availability_payload_offline.as_str(),
            ));
        }

        for (topic, entries) in &avail_map {
            if entries.len() < 2 {
                continue;
            }
            let (first_online, first_offline) = (entries[0].1, entries[0].2);
            for (sensor_id, online, offline) in &entries[1..] {
                if *online != first_online || *offline != first_offline {
                    errors.push(ValidationError {
                        what: crate::error::E_CONFIG_INVALID.into(),
                        detail: format!(
                            "sensor '{sensor_id}' shares availability_topic '{topic}' on broker \
                             '{broker}' with divergent literals (expected online='{first_online}' \
                             offline='{first_offline}')"
                        ),
                    });
                }
            }
        }
    }
}

/// Validate the `[daemon]` section: timeout bounds and the macOS idle-source
/// (`macos_idle_*`) bounds. The macOS fields are
/// validated unconditionally (not gated on `idle_source == "macos"`) — a
/// bogus value sitting dormant in the config until the operator flips
/// `idle_source` would surface as a startup failure at the worst possible
/// time; validating always catches it at `config-validate` time instead.
fn validate_daemon(cfg: &Config, errors: &mut Vec<ValidationError>) {
    let daemon = &cfg.daemon;
    if !(Duration::from_millis(100)..=Duration::from_secs(30)).contains(&daemon.ddc_wake_settle) {
        errors.push(ValidationError {
            what: "E_CONFIG_INVALID".into(),
            detail: format!(
                "daemon.ddc_wake_settle {:?} is out of range — allowed: 100ms..=30s",
                daemon.ddc_wake_settle
            ),
        });
    }

    if daemon.pair_timeout < Duration::from_secs(30)
        || daemon.pair_timeout > Duration::from_secs(300)
    {
        errors.push(ValidationError {
            what: "E_CONFIG_INVALID".into(),
            detail: format!(
                "daemon.pair_timeout {:?} is out of range — allowed: 30s..=300s",
                daemon.pair_timeout
            ),
        });
    }

    if daemon.doctor_wake_settle < Duration::from_millis(100)
        || daemon.doctor_wake_settle > Duration::from_secs(30)
    {
        errors.push(ValidationError {
            what: "E_CONFIG_INVALID".into(),
            detail: format!(
                "daemon.doctor_wake_settle {:?} is out of range — allowed: 100ms..=30s",
                daemon.doctor_wake_settle
            ),
        });
    }

    if daemon.generation_barrier_ack_timeout.is_zero() {
        errors.push(ValidationError {
            what: "E_CONFIG_INVALID".into(),
            detail: "daemon.generation_barrier_ack_timeout must be > 0".into(),
        });
    }

    if daemon.macos_idle_frozen_polls < 2 {
        errors.push(ValidationError {
            what: "E_CONFIG_INVALID".into(),
            detail: format!(
                "daemon.macos_idle_frozen_polls {} is below the minimum of 2",
                daemon.macos_idle_frozen_polls
            ),
        });
    }

    if daemon.macos_idle_sanity_cap.is_zero() {
        errors.push(ValidationError {
            what: "E_CONFIG_INVALID".into(),
            detail: "daemon.macos_idle_sanity_cap must be > 0".into(),
        });
    }

    if daemon.macos_idle_startup_grace.is_zero() {
        errors.push(ValidationError {
            what: "E_CONFIG_INVALID".into(),
            detail: "daemon.macos_idle_startup_grace must be > 0".into(),
        });
    }
}

/// Validate the `[notifications]` section: threshold floor and cooldown floor.
fn validate_notifications(cfg: &Config, errors: &mut Vec<ValidationError>) {
    let notifications = &cfg.notifications;

    if notifications.wake_attempt_threshold == 0 {
        errors.push(ValidationError {
            what: "E_CONFIG_INVALID".into(),
            detail: format!(
                "notifications.wake_attempt_threshold {} is below the minimum of 1",
                notifications.wake_attempt_threshold
            ),
        });
    }

    if notifications.cooldown < Duration::from_secs(60) {
        errors.push(ValidationError {
            what: "E_CONFIG_INVALID".into(),
            detail: format!(
                "notifications.cooldown {:?} is below the 1m floor",
                notifications.cooldown
            ),
        });
    }
}

/// Validate the `[watchdog]` section: `stability_window` floor.
fn validate_watchdog(cfg: &Config, errors: &mut Vec<ValidationError>) {
    let watchdog = &cfg.watchdog;
    if watchdog.stability_window < Duration::from_secs(30) {
        errors.push(ValidationError {
            what: "E_CONFIG_INVALID".into(),
            detail: format!(
                "watchdog.stability_window {:?} is below the 30s floor",
                watchdog.stability_window
            ),
        });
    }
}
/// Validate the `[audio]` section: duration floors/ceilings, non-empty role
/// strings, the F16 `playback_roles = []` trap, and a non-empty
/// `pw_dump_command`.
fn validate_coordination(cfg: &Config, errors: &mut Vec<ValidationError>) {
    if cfg.coordination.poll_interval < Duration::from_secs(1) {
        errors.push(ValidationError {
            what: crate::error::E_CONFIG_INVALID.into(),
            detail: format!(
                "coordination poll_interval {:?} is below the minimum of 1s",
                cfg.coordination.poll_interval
            ),
        });
    }
    if let Some(explicit) = cfg.coordination.state_poll_interval
        && explicit < cfg.coordination.poll_interval
    {
        errors.push(ValidationError {
            what: crate::error::E_CONFIG_INVALID.into(),
            detail: format!(
                "coordination state_poll_interval {explicit:?} must be >= poll_interval {:?}",
                cfg.coordination.poll_interval
            ),
        });
    }
    validate_loss_confirmations(&cfg.coordination, errors);
    if cfg.coordination.flap_window < cfg.coordination.poll_interval {
        errors.push(ValidationError {
            what: crate::error::E_CONFIG_INVALID.into(),
            detail: format!(
                "coordination flap_window {:?} must be >= poll_interval {:?}",
                cfg.coordination.flap_window, cfg.coordination.poll_interval
            ),
        });
    }
    if cfg.coordination.flap_threshold < 2 {
        errors.push(ValidationError {
            what: crate::error::E_CONFIG_INVALID.into(),
            detail: format!(
                "coordination flap_threshold {} must be >= 2",
                cfg.coordination.flap_threshold
            ),
        });
    }
    if cfg.coordination.flap_settle < cfg.coordination.poll_interval {
        errors.push(ValidationError {
            what: crate::error::E_CONFIG_INVALID.into(),
            detail: format!(
                "coordination flap_settle {:?} must be >= poll_interval {:?}",
                cfg.coordination.flap_settle, cfg.coordination.poll_interval
            ),
        });
    }
    if !(1..=10).contains(&cfg.coordination.reprobe_failure_threshold) {
        errors.push(ValidationError {
            what: crate::error::E_CONFIG_INVALID.into(),
            detail: format!(
                "coordination reprobe_failure_threshold {} is outside the permitted 1..=10 range",
                cfg.coordination.reprobe_failure_threshold
            ),
        });
    }
    if cfg.coordination.reprobe_interval < cfg.coordination.poll_interval {
        errors.push(ValidationError {
            what: crate::error::E_CONFIG_INVALID.into(),
            detail: format!(
                "coordination reprobe_interval {:?} must be >= poll_interval {:?}",
                cfg.coordination.reprobe_interval, cfg.coordination.poll_interval
            ),
        });
    }
    if cfg.coordination.reprobe_interval > super::defaults::COORDINATION_REPROBE_MAX_INTERVAL {
        errors.push(ValidationError {
            what: crate::error::E_CONFIG_INVALID.into(),
            detail: format!(
                "coordination reprobe_interval {:?} exceeds the maximum of {:?}",
                cfg.coordination.reprobe_interval,
                super::defaults::COORDINATION_REPROBE_MAX_INTERVAL
            ),
        });
    }
    if let Some(hotkey) = cfg.keymap.claim_hotkey.as_deref()
        && !is_conservative_accelerator(hotkey)
    {
        errors.push(ValidationError {
            what: crate::error::E_CONFIG_INVALID.into(),
            detail: format!("keymap claim_hotkey {hotkey:?} is not a valid accelerator"),
        });
    }
}

/// Validate `coordination.loss_confirmations` against `1..=10`. The floor
/// protects against a misconfiguration that would commit a loss on no
/// observation at all; the ceiling protects against a value that would
/// deadlock a real handoff behind a 20s+ window on a 2s poll (issue #134).
fn validate_loss_confirmations(
    coordination: &super::schema::CoordinationConfig,
    errors: &mut Vec<ValidationError>,
) {
    if !(1..=10).contains(&coordination.loss_confirmations) {
        errors.push(ValidationError {
            what: crate::error::E_CONFIG_INVALID.into(),
            detail: format!(
                "coordination loss_confirmations {} is outside the permitted 1..=10 range",
                coordination.loss_confirmations
            ),
        });
    }
}

fn is_conservative_accelerator(value: &str) -> bool {
    let mut tokens = value.split('+').peekable();
    let Some(key) = tokens.next_back() else {
        return false;
    };
    !key.is_empty()
        && key
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '-')
        && tokens.all(|modifier| matches!(modifier, "Alt" | "Control" | "Meta" | "Shift" | "Super"))
}

/// Validate the opt-in `[publish]` section (issue #105).
///
/// Disabled-by-default: when `enabled = false` the broker URL is ignored.
/// When enabled, the broker URL must be present and parseable by the
/// shared [`crate::mqtt::parse_broker_url`] (the same parser used by every
/// MQTT sensor). Credentials, if any, are looked up by the EXACT broker
/// URL string — matching the sensor-side convention so a publish broker
/// can share an entry with `creds.mqtt` without a second copy.
fn validate_publish(cfg: &Config, creds: &Credentials, errors: &mut Vec<ValidationError>) {
    let publish = &cfg.publish;

    if !publish.enabled {
        // Disabled: broker URL is irrelevant. Anything else is a no-op.
        return;
    }

    let Some(url) = publish.broker_url.as_deref() else {
        errors.push(ValidationError {
            what: crate::error::E_CONFIG_INVALID.into(),
            detail: "publish.broker_url is required when publish.enabled = true".into(),
        });
        return;
    };

    if url.is_empty() {
        errors.push(ValidationError {
            what: crate::error::E_CONFIG_INVALID.into(),
            detail: "publish.broker_url is set but empty".into(),
        });
        return;
    }

    match parse_broker_url(url) {
        Ok((host, _port)) => {
            if host.is_empty() {
                errors.push(ValidationError {
                    what: crate::error::E_CONFIG_INVALID.into(),
                    detail: format!("publish.broker_url {url:?} has no resolvable host"),
                });
            }
        }
        Err(err) => {
            errors.push(ValidationError {
                what: crate::error::E_CONFIG_INVALID.into(),
                detail: format!("publish.broker_url {url:?} is invalid: {err}"),
            });
        }
    }

    if let Some(topic) = nonempty(&publish.base_topic) {
        if topic.contains('#') || topic.contains('+') {
            errors.push(ValidationError {
                what: crate::error::E_CONFIG_INVALID.into(),
                detail: "publish.base_topic must not contain MQTT wildcards '+' or '#'".into(),
            });
        }
    } else {
        errors.push(ValidationError {
            what: crate::error::E_CONFIG_INVALID.into(),
            detail: "publish.base_topic must be non-empty".into(),
        });
    }
    if let Some(prefix) = nonempty(&publish.discovery_prefix) {
        if prefix.contains('#') || prefix.contains('+') {
            errors.push(ValidationError {
                what: crate::error::E_CONFIG_INVALID.into(),
                detail: "publish.discovery_prefix must not contain MQTT wildcards '+' or '#'"
                    .into(),
            });
        }
    } else {
        errors.push(ValidationError {
            what: crate::error::E_CONFIG_INVALID.into(),
            detail: "publish.discovery_prefix must be non-empty".into(),
        });
    }
    if let Some(id) = nonempty(&publish.instance_id) {
        // The sanitizer at publish-time can map any string to a safe form,
        // so we only reject the literal empty case here.
        let _ = id; // silence unused warning if validator logic ever changes
    } else {
        errors.push(ValidationError {
            what: crate::error::E_CONFIG_INVALID.into(),
            detail: "publish.instance_id must be non-empty".into(),
        });
    }

    // Credentials are looked up by EXACT broker URL string; a missing
    // entry means anonymous connect (matching the MQTT sensor convention).
    // Validation does not require a credential entry — the runtime
    // publisher logs a single `publish_no_credentials` WARN on first
    // connect so operators see the choice, but the daemon is not blocked.
    let _ = creds;
}

fn nonempty(s: &str) -> Option<&str> {
    if s.is_empty() { None } else { Some(s) }
}

fn validate_audio(cfg: &Config, errors: &mut Vec<ValidationError>) {
    let audio = &cfg.audio;
    if audio.poll_interval < Duration::from_secs(1) {
        errors.push(ValidationError {
            what: "E_CONFIG_INVALID".into(),
            detail: format!(
                "audio.poll_interval {:?} is below the 1s floor",
                audio.poll_interval
            ),
        });
    }
    let ten_times_poll = audio.poll_interval.saturating_mul(10);
    if audio.min_active > ten_times_poll {
        errors.push(ValidationError {
            what: "E_CONFIG_INVALID".into(),
            detail: format!(
                "audio.min_active {:?} exceeds 10x audio.poll_interval {:?} ({ten_times_poll:?})",
                audio.min_active, audio.poll_interval
            ),
        });
    }
    for role in &audio.call_roles {
        if role.is_empty() {
            errors.push(ValidationError {
                what: "E_CONFIG_INVALID".into(),
                detail: "audio.call_roles contains an empty string".into(),
            });
            break;
        }
    }
    if let Some(roles) = &audio.playback_roles {
        if roles.is_empty() {
            errors.push(ValidationError {
                what: "E_CONFIG_INVALID".into(),
                detail: "audio.playback_roles is set but empty — an explicitly empty list \
                          silently disables playback inhibition; omit the key instead to \
                          accept every non-call running output stream"
                    .into(),
            });
        } else if roles.iter().any(String::is_empty) {
            errors.push(ValidationError {
                what: "E_CONFIG_INVALID".into(),
                detail: "audio.playback_roles contains an empty string".into(),
            });
        }
    }
    if audio.pw_dump_command.is_empty() {
        errors.push(ValidationError {
            what: "E_CONFIG_INVALID".into(),
            detail: "audio.pw_dump_command must be non-empty".into(),
        });
    }
}

/// Validate the `[wear]` section: duration floors, cross-field ordering
/// (`persist_interval` vs `sample_interval`), grid dimension range, and
/// fraction bounds.
#[allow(clippy::too_many_lines)] // one flat list of independent range checks; extracting helpers would scatter the logic
fn validate_wear(cfg: &Config, errors: &mut Vec<ValidationError>) {
    let wear = &cfg.wear;
    let sampling = &wear.active_sampling;

    if sampling.enabled {
        if wear.sample_interval < Duration::from_secs(2) {
            errors.push(ValidationError {
                what: "E_CONFIG_INVALID".into(),
                detail: "sample_interval too short for active sampling (needs >= 2s)".into(),
            });
        }
        let selected = sampling.selected_displays();
        if selected.is_empty() {
            errors.push(ValidationError {
                what: "E_CONFIG_INVALID".into(),
                detail: "wear.active_sampling.sampled_display is required when enabled".into(),
            });
        }
        for display_id in &selected {
            match cfg.displays.get(display_id) {
                None => errors.push(ValidationError {
                    what: "E_CONFIG_INVALID".into(),
                    detail: format!(
                        "wear.active_sampling.sampled_display '{display_id}' is not configured"
                    ),
                }),
                Some(display)
                    if !display.is_sampling_eligible()
                        || (display.compositor_output.is_some()
                            && display
                                .sampling
                                .as_ref()
                                .and_then(|s| s.expected_source.as_ref())
                                .is_none_or(String::is_empty)) =>
                {
                    let remote_without_source = display.compositor_output.is_some();
                    let detail = if remote_without_source {
                        format!(
                            "sampled display '{display_id}' is remote-controlled: sampling requires [displays.{display_id}.sampling] expected_source"
                        )
                    } else {
                        format!(
                            "wear.active_sampling.sampled_display '{display_id}' is not wear-tracked eligible"
                        )
                    };
                    errors.push(ValidationError {
                        what: "E_CONFIG_INVALID".into(),
                        detail,
                    });
                }
                Some(_) => {}
            }
        }
        if sampling.capture_timeout < Duration::from_secs(1) {
            errors.push(ValidationError {
                what: "E_CONFIG_INVALID".into(),
                detail: format!(
                    "wear.active_sampling.capture_timeout {:?} is below the 1s floor",
                    sampling.capture_timeout
                ),
            });
        }
        if sampling.capture_timeout > Duration::from_secs(30) {
            errors.push(ValidationError {
                what: "E_CONFIG_INVALID".into(),
                detail: format!(
                    "wear.active_sampling.capture_timeout {:?} exceeds the 30s ceiling",
                    sampling.capture_timeout
                ),
            });
        }
        if wear.sample_interval >= Duration::from_secs(2)
            && sampling.capture_timeout > wear.sample_interval / 2
        {
            errors.push(ValidationError {
                what: "E_CONFIG_INVALID".into(),
                detail:
                    "wear.active_sampling.capture_timeout must be <= half of wear.sample_interval"
                        .into(),
            });
        }
        if sampling.failure_threshold == 0 {
            errors.push(ValidationError {
                what: "E_CONFIG_INVALID".into(),
                detail: "wear.active_sampling.failure_threshold must be >= 1".into(),
            });
        }
        if sampling.circuit_reset_after < Duration::from_secs(30) {
            errors.push(ValidationError {
                what: "E_CONFIG_INVALID".into(),
                detail: format!(
                    "wear.active_sampling.circuit_reset_after {:?} is below the 30s floor",
                    sampling.circuit_reset_after
                ),
            });
        }
    }

    if wear.sample_interval < Duration::from_secs(5) {
        errors.push(ValidationError {
            what: "E_CONFIG_INVALID".into(),
            detail: format!(
                "wear.sample_interval {:?} is below the 5s floor",
                wear.sample_interval
            ),
        });
    }

    if wear.persist_interval < wear.sample_interval {
        errors.push(ValidationError {
            what: "E_CONFIG_INVALID".into(),
            detail: format!(
                "wear.persist_interval {:?} must be >= wear.sample_interval {:?}",
                wear.persist_interval, wear.sample_interval
            ),
        });
    }

    if wear.read_timeout < Duration::from_millis(500) {
        errors.push(ValidationError {
            what: "E_CONFIG_INVALID".into(),
            detail: format!(
                "wear.read_timeout {:?} is below the 500ms floor",
                wear.read_timeout
            ),
        });
    }

    if !(4..=64).contains(&wear.grid_rows) {
        errors.push(ValidationError {
            what: "E_CONFIG_INVALID".into(),
            detail: format!(
                "wear.grid_rows {} is out of range — allowed: 4..=64",
                wear.grid_rows
            ),
        });
    }

    if !(4..=64).contains(&wear.grid_cols) {
        errors.push(ValidationError {
            what: "E_CONFIG_INVALID".into(),
            detail: format!(
                "wear.grid_cols {} is out of range — allowed: 4..=64",
                wear.grid_cols
            ),
        });
    }

    if !(0.0..=1.0).contains(&wear.fallback_brightness) {
        errors.push(ValidationError {
            what: "E_CONFIG_INVALID".into(),
            detail: format!(
                "wear.fallback_brightness {} is out of range — allowed: 0.0..=1.0",
                wear.fallback_brightness
            ),
        });
    }

    if !(0.0..=1.0).contains(&wear.screensaver_factor) {
        errors.push(ValidationError {
            what: "E_CONFIG_INVALID".into(),
            detail: format!(
                "wear.screensaver_factor {} is out of range — allowed: 0.0..=1.0",
                wear.screensaver_factor
            ),
        });
    }

    if wear.short_cycle_dwell < Duration::from_secs(60) {
        errors.push(ValidationError {
            what: "E_CONFIG_INVALID".into(),
            detail: format!(
                "wear.short_cycle_dwell {:?} is below the 1m floor",
                wear.short_cycle_dwell
            ),
        });
    }

    if wear.advisory_after < Duration::from_secs(3600) {
        errors.push(ValidationError {
            what: "E_CONFIG_INVALID".into(),
            detail: format!(
                "wear.advisory_after {:?} is below the 1h floor",
                wear.advisory_after
            ),
        });
    }

    // ── Per-display screensaver shift-key range checks ──────────────────
    for (display_id, dc) in &cfg.displays {
        let Some(ss) = &dc.screensaver else {
            continue;
        };
        if ss.shift_px > 8 {
            errors.push(ValidationError {
                what: "E_CONFIG_INVALID".into(),
                detail: format!(
                    "display '{display_id}' screensaver shift_px {} is out of range — \
                     allowed: 0..=8",
                    ss.shift_px
                ),
            });
        }
        if ss.shift_interval < Duration::from_secs(10) {
            errors.push(ValidationError {
                what: "E_CONFIG_INVALID".into(),
                detail: format!(
                    "display '{display_id}' screensaver shift_interval {:?} is below \
                     the 10s floor",
                    ss.shift_interval
                ),
            });
        }
    }
}

/// Validate all zones: member resolution, mode coherence, cycles, empty members.
fn validate_zones(
    cfg: &Config,
    sensor_set: &HashSet<&str>,
    zone_names: &HashSet<&str>,
    sensor_inventory: &[SensorId],
    errors: &mut Vec<ValidationError>,
) {
    // Build ZoneSpecs from zone configs (converting errors to ValidationError).
    let mut specs: Vec<ZoneSpec> = Vec::new();
    for (zone_id, zc) in &cfg.zones {
        // Empty members check.
        if zc.members.is_empty() {
            errors.push(ValidationError {
                what: "empty zone".into(),
                detail: format!("zone '{zone_id}' has no members"),
            });
            // Skip member resolution — can't validate further.
            continue;
        }

        // Resolve each member string.
        let mut member_ok = true;
        for raw in &zc.members {
            if let Some(zone_ref) = raw.strip_prefix("zone:") {
                if !zone_names.contains(zone_ref) {
                    errors.push(ValidationError {
                        what: "unknown zone reference".into(),
                        detail: format!(
                            "zone '{zone_id}' references unknown nested zone '{zone_ref}'"
                        ),
                    });
                    member_ok = false;
                }
            } else if !sensor_set.contains(raw.as_str()) {
                errors.push(ValidationError {
                    what: "unknown sensor reference".into(),
                    detail: format!("zone '{zone_id}' references unknown sensor '{raw}'"),
                });
                member_ok = false;
            }
        }

        if !member_ok {
            // Can't build a valid ZoneSpec — skip further zone validation for
            // this zone.
            continue;
        }

        match zc.to_zone_spec(zone_id) {
            Ok(spec) => specs.push(spec),
            Err(e) => {
                let msg = e.to_string();
                errors.push(ValidationError {
                    what: "invalid zone config".into(),
                    detail: msg
                        .strip_prefix("E_CONFIG_INVALID: ")
                        .unwrap_or(&msg)
                        .to_string(),
                });
            }
        }
    }

    // Use ZoneEngine::new to detect cycles and other construction-time errors.
    if !specs.is_empty() && !cfg.zones.is_empty() {
        match ZoneEngine::new(specs, sensor_inventory) {
            Ok(_) => {} // Construction succeeded.
            Err(e) => {
                let msg = e.to_string();
                let detail = msg
                    .strip_prefix("E_CONFIG_INVALID: ")
                    .or_else(|| msg.strip_prefix("E_ZONE_CYCLE: "))
                    .or_else(|| msg.strip_prefix("E_ZONE_UNKNOWN_MEMBER: "))
                    .unwrap_or(&msg)
                    .to_string();
                errors.push(ValidationError {
                    what: "zone validation error".into(),
                    detail,
                });
            }
        }
    }
}

/// Validate a single display: controllers, modes (against union), per-controller
/// required fields.
#[allow(clippy::too_many_lines)] // per-controller field checks add bulk; extracting helpers would scatter the logic
#[cfg(test)]
fn validate_display(
    display_id: &str,
    dc: &DisplayConfig,
    capabilities: &HashMap<String, Vec<BlankMode>>,
    creds: &Credentials,
    errors: &mut Vec<ValidationError>,
) {
    validate_display_with_input_source_readers(
        display_id,
        dc,
        capabilities,
        &HashSet::new(),
        creds,
        false,
        errors,
    );
}

#[allow(clippy::too_many_lines)] // per-controller field checks keep this validator grep-stable.
fn validate_display_with_input_source_readers(
    display_id: &str,
    dc: &DisplayConfig,
    capabilities: &HashMap<String, Vec<BlankMode>>,
    input_source_readers: &HashSet<String>,
    creds: &Credentials,
    has_mqtt_broker: bool,
    errors: &mut Vec<ValidationError>,
) {
    if dc
        .compositor_output
        .as_ref()
        .is_some_and(|output| output.trim().is_empty())
    {
        errors.push(ValidationError {
            what: crate::error::E_CONFIG_INVALID.into(),
            detail: format!("display '{display_id}' compositor_output must not be empty"),
        });
    }

    if let Some(panel) = &dc.output_panel {
        if panel.trim().is_empty() {
            errors.push(ValidationError {
                what: crate::error::E_CONFIG_INVALID.into(),
                detail: format!("display '{display_id}' output_panel must not be empty"),
            });
        }
        if dc.compositor_output.is_none()
            && dc
                .output
                .as_deref()
                .is_none_or(|output| output.trim().is_empty())
        {
            errors.push(ValidationError {
                what: crate::error::E_CONFIG_INVALID.into(),
                detail: format!(
                    "display '{display_id}' output_panel requires output or compositor_output"
                ),
            });
        }
    }

    if let Some(sampling) = &dc.sampling {
        if sampling
            .expected_source
            .as_ref()
            .is_some_and(|source| source.trim().is_empty())
        {
            errors.push(ValidationError {
                what: crate::error::E_CONFIG_INVALID.into(),
                detail: format!(
                    "display '{display_id}' sampling.expected_source must not be empty"
                ),
            });
        }
        if sampling.expected_source.is_some()
            && !dc
                .controllers
                .iter()
                .any(|controller| controller == "samsung-tizen")
        {
            errors.push(ValidationError {
                what: crate::error::E_CONFIG_INVALID.into(),
                detail: "expected_source requires a samsung-tizen controller".into(),
            });
        }
        if !(Duration::from_secs(5)..=Duration::from_secs(300))
            .contains(&sampling.source_poll_interval)
        {
            errors.push(ValidationError {
                what: crate::error::E_CONFIG_INVALID.into(),
                detail: format!(
                    "display '{display_id}' sampling.source_poll_interval {:?} is out of range — allowed: 5s..=300s",
                    sampling.source_poll_interval
                ),
            });
        }
        // watched_apps entries must be non-empty (Tizen app ids are
        // numeric strings); duplicates collapse to a single per-id probe
        // but the validator rejects them so the operator's catalog stays
        // grep-stable and the visible-app trace logs read consistently.
        for (index, app_id) in sampling.watched_apps.iter().enumerate() {
            if app_id.trim().is_empty() {
                errors.push(ValidationError {
                    what: crate::error::E_CONFIG_INVALID.into(),
                    detail: format!(
                        "display '{display_id}' sampling.watched_apps[{index}] must not be empty"
                    ),
                });
            }
        }
        let mut seen: HashSet<&str> = HashSet::new();
        for app_id in &sampling.watched_apps {
            seen.insert(app_id.as_str());
        }
        if seen.len() != sampling.watched_apps.len() {
            errors.push(ValidationError {
                what: crate::error::E_CONFIG_INVALID.into(),
                detail: format!(
                    "display '{display_id}' sampling.watched_apps contains duplicate entries"
                ),
            });
        }
    }

    // controllers must be non-empty.
    if dc.controllers.is_empty() {
        errors.push(ValidationError {
            what: "no controllers".into(),
            detail: format!("display '{display_id}' has no controllers"),
        });
        return;
    }

    match dc.scope {
        DisplayScope::Private => {
            if dc.shared_input_code.is_some() {
                errors.push(ValidationError {
                    what: crate::error::E_CONFIG_INVALID.into(),
                    detail: format!(
                        "display '{display_id}' is private but sets shared_input_code — remove it or set scope = \"shared\""
                    ),
                });
            }
            if dc.shared_input_write_code.is_some() {
                errors.push(ValidationError {
                    what: crate::error::E_CONFIG_INVALID.into(),
                    detail: format!(
                        "display '{display_id}' is private but sets shared_input_write_code — remove it or set scope = \"shared\""
                    ),
                });
            }
            if dc.shared_peer_input_code.is_some() {
                errors.push(ValidationError {
                    what: crate::error::E_CONFIG_INVALID.into(),
                    detail: format!(
                        "display '{display_id}' is private but sets shared_peer_input_code — remove it or set scope = \"shared\""
                    ),
                });
            }
            if dc.shared_peer_input_write_code.is_some() {
                errors.push(ValidationError {
                    what: crate::error::E_CONFIG_INVALID.into(),
                    detail: format!(
                        "display '{display_id}' is private but sets shared_peer_input_write_code — remove it or set scope = \"shared\""
                    ),
                });
            }
        }
        DisplayScope::Shared => {
            if dc.shared_input_code.is_none() {
                errors.push(ValidationError {
                    what: crate::error::E_CONFIG_INVALID.into(),
                    detail: format!(
                        "display '{display_id}' is shared but has no shared_input_code"
                    ),
                });
            }
            if dc.shared_input_write_code.is_some() && dc.shared_input_code.is_none() {
                errors.push(ValidationError {
                    what: crate::error::E_CONFIG_INVALID.into(),
                    detail: format!(
                        "display '{display_id}' sets shared_input_write_code without shared_input_code — the write code defaults to the read code, so set shared_input_code first"
                    ),
                });
            }
            if !dc
                .controllers
                .iter()
                .any(|controller| input_source_readers.contains(controller))
            {
                errors.push(ValidationError {
                    what: crate::error::E_CONFIG_INVALID.into(),
                    detail: format!(
                        "display '{display_id}' is shared but no controller in its chain can read the active input"
                    ),
                });
            }
            // ── Peer (push) validation ────────────────────────────────────
            if dc.shared_peer_input_write_code.is_some() {
                // Peer write requires a local read code.
                if dc.shared_input_code.is_none() {
                    errors.push(ValidationError {
                        what: crate::error::E_CONFIG_INVALID.into(),
                        detail: format!(
                            "display '{display_id}' sets shared_peer_input_write_code without shared_input_code — the local read code is required for peer push"
                        ),
                    });
                }
                // Peer write requires an input-source-capable writer.
                let has_writer = dc
                    .controllers
                    .iter()
                    .any(|controller| input_source_readers.contains(controller));
                if !has_writer {
                    errors.push(ValidationError {
                        what: crate::error::E_CONFIG_INVALID.into(),
                        detail: format!(
                            "display '{display_id}' sets shared_peer_input_write_code but no controller in its chain can write the active input"
                        ),
                    });
                }
            }
            // Peer read without peer write is invalid (can't verify a write
            // you can't make).
            if dc.shared_peer_input_code.is_some() && dc.shared_peer_input_write_code.is_none() {
                errors.push(ValidationError {
                    what: crate::error::E_CONFIG_INVALID.into(),
                    detail: format!(
                        "display '{display_id}' sets shared_peer_input_code without shared_peer_input_write_code — the peer read code is only meaningful with a peer write"
                    ),
                });
            }
        }
    }

    validate_input_lock(display_id, dc, has_mqtt_broker, errors);
    validate_hooks(display_id, dc, has_mqtt_broker, errors);

    // Build the union of supported modes across all controllers.
    let mut union_caps: HashSet<BlankMode> = HashSet::new();
    let mut unknown_controllers: Vec<&str> = Vec::new();

    for controller in &dc.controllers {
        match capabilities.get(controller.as_str()) {
            Some(caps) => {
                if controller == "command" || controller == "ha-passthrough" {
                    // For command / ha-passthrough, the display's `modes` list
                    // IS the capability set. An empty list contributes nothing
                    // (treated the same as `None` — the registry-builder
                    // refuses such configs outright, but validate is the
                    // authoritative layer for cross-cutting issues and must
                    // also flag the symptom).
                    if let Some(modes) = &dc.modes {
                        union_caps.extend(modes.iter().copied());
                    }
                } else {
                    union_caps.extend(caps.iter().copied());
                }
            }
            None => {
                unknown_controllers.push(controller);
            }
        }
    }

    for controller in &unknown_controllers {
        errors.push(ValidationError {
            what: "unknown controller".into(),
            detail: format!("display '{display_id}' uses unknown controller '{controller}'"),
        });
    }

    // If the union is empty (no controller — known or otherwise — contributes
    // any mode), the display cannot blank any mode. Surface this as a single
    // operator-facing error rather than also pointing at `blank_mode` and
    // `degraded_mode` as "unsupported" — those would always fail and would
    // duplicate the root cause. Unknown controllers are still reported
    // individually above; this error is the *capability* verdict.
    if union_caps.is_empty() {
        errors.push(ValidationError {
            what: "blank-incapable display".into(),
            detail: format!(
                "display '{display_id}' has no supported blank modes \
                 (controller chain produces an empty capability set)"
            ),
        });
    } else {
        // Mode-capability checks: use the ladder if present, otherwise the
        // desugar path via blank_mode.
        if !dc.ladder.is_empty() {
            // Ladder path: validate each Controller(mode) stage against the
            // union capability set.  Render stages are not checked here —
            // they are validated in the render-stage block below.
            for stage in &dc.ladder {
                if let StageKind::Controller(mode) = stage.kind
                    && !union_caps.contains(&mode)
                {
                    errors.push(ValidationError {
                        what: "unsupported blank mode".into(),
                        detail: format!(
                            "display '{display_id}' ladder stage {mode:?} is not supported \
                             by any controller"
                        ),
                    });
                }
            }
        } else if let Some(bm) = dc.blank_mode {
            // Desugar path — check as before.
            if !union_caps.contains(&bm) {
                errors.push(ValidationError {
                    what: "unsupported blank mode".into(),
                    detail: format!(
                        "display '{display_id}' blank_mode '{bm:?}' is not supported \
                         by any controller"
                    ),
                });
            }
        }

        // Check degraded_mode against the union (only relevant without ladder,
        // per exactly-one-of rule).
        if dc.ladder.is_empty()
            && let Some(dm) = &dc.degraded_mode
            && !union_caps.contains(dm)
        {
            errors.push(ValidationError {
                what: "unsupported degraded mode".into(),
                detail: format!(
                    "display '{display_id}' degraded_mode '{dm:?}' is not supported \
                     by any controller"
                ),
            });
        }
    }

    // ── Render-stage validation (R9 feature gate) ──────────────────────────
    let ladder = dc.normalized_ladder();
    let has_render = ladder.iter().any(|s| s.kind.is_render());

    if has_render {
        // Render-eligibility check: the display must have at least one local
        // controller and must not be composed solely of remote controllers.
        if !dc.is_render_eligible() {
            errors.push(ValidationError {
                what: crate::error::E_RENDER_UNAVAILABLE.into(),
                detail: format!(
                    "display '{display_id}' uses a render stage but has only remote \
                     controllers (render stages require a local output)"
                ),
            });
        }

        // Feature-gate check.
        // Output required for render stages: a wayland layer-shell overlay
        // needs a wl_output connector name.
        if dc.output.is_none() {
            errors.push(ValidationError {
                what: crate::error::E_CONFIG_INVALID.into(),
                detail: format!(
                    "display '{display_id}' has a render stage but no 'output' field — \
                     render stages need the wl_output connector (e.g. output = \"DP-1\")"
                ),
            });
        }

        #[cfg(not(feature = "render"))]
        {
            errors.push(ValidationError {
                what: crate::error::E_RENDER_UNAVAILABLE.into(),
                detail: format!(
                    "display '{display_id}' uses a render stage but dormant was built \
                     without the render feature"
                ),
            });
        }

        // Screensaver source check.
        for stage in &ladder {
            if stage.kind == StageKind::RenderScreensaver {
                let Some(ss) = &dc.screensaver else {
                    errors.push(ValidationError {
                        what: crate::error::E_SCREENSAVER_SOURCE.into(),
                        detail: format!(
                            "display '{display_id}' uses a RenderScreensaver stage \
                             but has no [displays.{display_id}.screensaver] section"
                        ),
                    });
                    continue;
                };
                let has_source = ss
                    .source
                    .iter()
                    .any(|s| s.path.is_some() || !s.urls.is_empty());
                if !has_source {
                    errors.push(ValidationError {
                        what: crate::error::E_SCREENSAVER_SOURCE.into(),
                        detail: format!(
                            "display '{display_id}' screensaver has no source with \
                             a path or urls"
                        ),
                    });
                }
                // Trigger check.
                if ss.trigger != "vacancy" {
                    errors.push(ValidationError {
                        what: crate::error::E_SCREENSAVER_SOURCE.into(),
                        detail: format!(
                            "trigger '{}' not supported — only \"vacancy\" is allowed",
                            ss.trigger
                        ),
                    });
                }
                // scale_mode value check: must be one of {fill, fit, stretch,
                // center} when set.  `None` falls back to Fill at the render
                // layer; this validator only rejects explicit unknown values.
                if let Some(ref sm) = ss.scale_mode
                    && !matches!(sm.as_str(), "fill" | "fit" | "stretch" | "center")
                {
                    errors.push(ValidationError {
                        what: crate::error::E_SCREENSAVER_SOURCE.into(),
                        detail: format!(
                            "display '{display_id}' screensaver scale_mode '{sm}' \
                             is unknown — allowed: \"fill\", \"fit\", \"stretch\", \"center\""
                        ),
                    });
                }
                // transition value check: must be one of {crossfade, none}
                // when set.  `None` falls back to Crossfade at the render
                // layer (the production default); this validator only
                // rejects explicit unknown values.
                if let Some(ref tr) = ss.transition
                    && !matches!(tr.as_str(), "crossfade" | "none")
                {
                    errors.push(ValidationError {
                        what: crate::error::E_SCREENSAVER_SOURCE.into(),
                        detail: format!(
                            "display '{display_id}' screensaver transition '{tr}' \
                             is unknown — allowed: \"crossfade\", \"none\""
                        ),
                    });
                }
                for (name, value) in [
                    ("wear_temperature", ss.wear_temperature),
                    ("shift_heat_bias", ss.shift_heat_bias),
                ] {
                    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                        errors.push(ValidationError {
                            what: crate::error::E_SCREENSAVER_SOURCE.into(),
                            detail: format!(
                                "display '{display_id}' screensaver {name} {value} is out of range — allowed: 0.0..=1.0"
                            ),
                        });
                    }
                }

                // transition_duration bounds: when set, must be in
                // [100 ms, 10 s].  Long blurs lose the visual cue that the
                // playlist is moving; very short blurs visibly skip.  The
                // hard upper bound also caps the worst-case blend work per
                // item switch (timer ticks * frame size).
                if let Some(d) = ss.transition_duration
                    && (d < Duration::from_millis(100) || d > Duration::from_secs(10))
                {
                    errors.push(ValidationError {
                        what: crate::error::E_SCREENSAVER_SOURCE.into(),
                        detail: format!(
                            "display '{display_id}' screensaver transition_duration \
                             {d:?} is out of range — allowed: 100ms..=10s"
                        ),
                    });
                }

                // Per-source checks.
                for (i, src) in ss.source.iter().enumerate() {
                    // Source must have exactly one of path or non-empty
                    // urls — not both AND not neither.
                    if src.path.is_none() && src.urls.is_empty() {
                        errors.push(ValidationError {
                            what: crate::error::E_SCREENSAVER_SOURCE.into(),
                            detail: format!(
                                "display '{display_id}' screensaver source {i} has neither \
                                 path nor urls — each source needs exactly one"
                            ),
                        });
                    }
                    if src.path.is_some() && !src.urls.is_empty() {
                        errors.push(ValidationError {
                            what: crate::error::E_SCREENSAVER_SOURCE.into(),
                            detail: format!(
                                "display '{display_id}' screensaver source {i} sets both \
                                 path and urls — pick exactly one"
                            ),
                        });
                    }
                    // shuffle + order exactly-one: validation guarantees they
                    // are never both set, so playlist.rs never hits the
                    // shuffle-wins branch at runtime.
                    if src.shuffle && src.order.is_some() {
                        errors.push(ValidationError {
                            what: crate::error::E_SCREENSAVER_SOURCE.into(),
                            detail: format!(
                                "display '{display_id}' screensaver source {i} sets both \
                                 shuffle and order — pick exactly one"
                            ),
                        });
                    }
                    // order must be a known value.
                    if let Some(ref ord) = src.order
                        && !matches!(ord.as_str(), "sequential" | "wear-even")
                    {
                        errors.push(ValidationError {
                            what: crate::error::E_SCREENSAVER_SOURCE.into(),
                            detail: format!(
                                "display '{display_id}' screensaver source {i} \
                                 order '{ord}' is unknown — allowed: \"sequential\", \"wear-even\""
                            ),
                        });
                    }
                    if let Some(ref tag) = src.wear_tag
                        && !matches!(tag.as_str(), "dark" | "medium" | "bright")
                    {
                        errors.push(ValidationError {
                            what: crate::error::E_SCREENSAVER_SOURCE.into(),
                            detail: format!(
                                "display '{display_id}' screensaver source {i} wear_tag '{tag}' is unknown — allowed: \"dark\", \"medium\", \"bright\""
                            ),
                        });
                    }
                    // image_duration must be non-zero when set.
                    if let Some(d) = src.image_duration
                        && d.as_secs() == 0
                    {
                        errors.push(ValidationError {
                            what: "invalid duration".into(),
                            detail: format!(
                                "display '{display_id}' screensaver source {i} \
                                 image_duration must be > 0"
                            ),
                        });
                    }
                }
            }
        }
    }

    // ── Dwell rules ────────────────────────────────────────────────────────
    // Every non-terminal stage must have a dwell.  The terminal stage's dwell
    // is ignored (optional — warn-worthy but not an error here).
    let stage_count = ladder.len();
    for (i, stage) in ladder.iter().enumerate() {
        let is_terminal = i + 1 == stage_count;
        if !is_terminal && stage.dwell.is_none() {
            errors.push(ValidationError {
                what: "missing dwell".into(),
                detail: format!(
                    "non-terminal ladder stage ({i}) for display '{display_id}' needs dwell"
                ),
            });
        }
    }

    // Empty ladder explicitly set is invalid.
    if !ladder.is_empty() && dc.ladder.is_empty() && dc.blank_mode.is_none() {
        // This case is caught by the exactly-one-of check in load_config,
        // but guard here as well for programmatic callers.
        errors.push(ValidationError {
            what: "empty ladder".into(),
            detail: format!(
                "display '{display_id}' has an empty ladder — either set ladder stages \
                 or use blank_mode"
            ),
        });
    }

    // Per-controller required field checks (still per-controller).
    for (controller_index, controller) in dc.controllers.iter().enumerate() {
        match controller.as_str() {
            "samsung-tizen" => {
                if dc.host.is_none() {
                    errors.push(ValidationError {
                        what: "missing field".into(),
                        detail: format!(
                            "display '{display_id}' uses samsung-tizen but has no 'host' field"
                        ),
                    });
                }
                // Check credentials for this host.
                if let Some(host) = &dc.host
                    && !creds.samsung.contains_key(host.as_str())
                {
                    errors.push(ValidationError {
                        what: "missing credential".into(),
                        detail: format!(
                            "display '{display_id}' (host '{host}') needs a samsung token in credentials"
                        ),
                    });
                }
            }
            "ha-passthrough" => {
                if dc.ha_url.is_none() {
                    errors.push(ValidationError {
                        what: "missing field".into(),
                        detail: format!(
                            "display '{display_id}' uses ha-passthrough but has no 'ha_url' field"
                        ),
                    });
                }
                if dc.blank_service.is_none() {
                    errors.push(ValidationError {
                        what: "missing field".into(),
                        detail: format!(
                            "display '{display_id}' uses ha-passthrough but has no 'blank_service' field"
                        ),
                    });
                }
                if dc.wake_service.is_none() {
                    errors.push(ValidationError {
                        what: "missing field".into(),
                        detail: format!(
                            "display '{display_id}' uses ha-passthrough but has no 'wake_service' field"
                        ),
                    });
                }
                // An empty `modes` list is treated as missing — a config-validity
                // concern, not a missing-field one, so the registry builder
                // and the per-controller check agree on the wording.
                if dc.modes.as_ref().is_none_or(Vec::is_empty) {
                    errors.push(ValidationError {
                        what: "missing field".into(),
                        detail: format!(
                            "display '{display_id}' uses ha-passthrough but has no 'modes' (or modes is empty)"
                        ),
                    });
                }
                if creds.ha_token.is_none() {
                    errors.push(ValidationError {
                        what: "missing credential".into(),
                        detail: format!(
                            "display '{display_id}' uses ha-passthrough but no ha_token is configured"
                        ),
                    });
                }
            }
            "command" => {
                if dc.blank_command.is_none() {
                    errors.push(ValidationError {
                        what: "missing field".into(),
                        detail: format!(
                            "display '{display_id}' uses command but has no 'blank_command' field"
                        ),
                    });
                }
                if dc.wake_command.is_none() {
                    errors.push(ValidationError {
                        what: "missing field".into(),
                        detail: format!(
                            "display '{display_id}' uses command but has no 'wake_command' field"
                        ),
                    });
                }
                if dc.modes.as_ref().is_none_or(Vec::is_empty) {
                    errors.push(ValidationError {
                        what: "missing field".into(),
                        detail: format!(
                            "display '{display_id}' uses command but has no 'modes' (or modes is empty)"
                        ),
                    });
                }
            }
            "macos-gamma-black" => {
                // Task 4 ratified selector contract: this controller is
                // addressed by a stable `cg:<lowercase-cfuuid>` selector,
                // sourced from `output`, and NEVER a main-display fallback —
                // missing `output` is a hard validation error, not a
                // silently-degraded default.
                match &dc.output {
                    None => {
                        errors.push(ValidationError {
                            what: "missing field".into(),
                            detail: format!(
                                "display '{display_id}' uses macos-gamma-black but has no \
                                 'output' field (expected \"cg:<uuid>\", e.g. \
                                 output = \"cg:e33e5bf7-...\") — there is no main-display \
                                 fallback for this controller"
                            ),
                        });
                    }
                    Some(output) => {
                        if let Some(uuid) = output.strip_prefix("cg:") {
                            if uuid.is_empty() {
                                errors.push(ValidationError {
                                    what: "invalid selector".into(),
                                    detail: format!(
                                        "display '{display_id}' macos-gamma-black 'output' \
                                         \"{output}\" has an empty UUID after the 'cg:' prefix"
                                    ),
                                });
                            } else if uuid.chars().any(|c| c.is_ascii_uppercase()) {
                                errors.push(ValidationError {
                                    what: "invalid selector".into(),
                                    detail: format!(
                                        "display '{display_id}' macos-gamma-black 'output' \
                                         \"{output}\" must be lowercase (got an uppercase \
                                         character in the UUID)"
                                    ),
                                });
                            }
                        } else {
                            errors.push(ValidationError {
                                what: "invalid selector".into(),
                                detail: format!(
                                    "display '{display_id}' macos-gamma-black 'output' \
                                     \"{output}\" must start with \"cg:\" (the Task 4 ratified \
                                     stable-UUID selector contract)"
                                ),
                            });
                        }
                    }
                }
            }
            "macos-display-sleep" => {
                // Display sleep is global, so a leading instance must reject
                // named selectors. In a fallback position, `output` belongs
                // to an earlier controller and is ignored here.
                if controller_index == 0
                    && let Some(output) = &dc.output
                    && output != "all"
                {
                    errors.push(ValidationError {
                        what: "invalid selector".into(),
                        detail: format!(
                            "display '{display_id}' macos-display-sleep 'output' \"{output}\" \
                             must be absent or the literal \"all\" — this controller is a \
                             GLOBAL fallback with no per-display targeting surface (it puts \
                             every display to sleep via pmset displaysleepnow)"
                        ),
                    });
                }
            }
            // kwin-dpms and ddcci have no required fields beyond the defaults.
            _ => {}
        }
    }

    // ── Restore-level guards ────────────────────────────────────────────
    // A zero restore level would wake to a dark panel (fail-toward-visible
    // requires at least 1). Reject here so the operator finds out at
    // config-validate time, not at the first wake after a restart.
    if dc.samsung_restore_backlight == 0 {
        errors.push(ValidationError {
            what: "invalid samsung_restore_backlight".into(),
            detail: format!(
                "display '{display_id}' samsung_restore_backlight is 0 — \
                 a zero restore level would wake to a dark panel; minimum is 1"
            ),
        });
    } else if dc.samsung_restore_backlight > 50 {
        errors.push(ValidationError {
            what: "invalid samsung_restore_backlight".into(),
            detail: format!(
                "display '{display_id}' samsung_restore_backlight {} is out of \
                 range — allowed: 1..=50 (Samsung IP-Control backlight scale)",
                dc.samsung_restore_backlight
            ),
        });
    }

    if dc.restore_brightness == 0 {
        errors.push(ValidationError {
            what: "invalid restore_brightness".into(),
            detail: format!(
                "display '{display_id}' restore_brightness is 0 — \
                 a zero restore level would wake to a dark panel; minimum is 1"
            ),
        });
    }
}

fn validate_input_lock(
    display: &str,
    dc: &DisplayConfig,
    has_mqtt_broker: bool,
    errors: &mut Vec<ValidationError>,
) {
    if dc
        .input_lock
        .is_some_and(|code| !dc.accepts_input_lock(code))
    {
        errors.push(ValidationError {
            what: crate::error::E_CONFIG_INVALID.into(),
            detail: format!("display '{display}' input_lock requires shared scope and a configured input read code"),
        });
    }
    if let Some(topic) = &dc.input_lock_topic
        && (dc.scope != DisplayScope::Shared
            || !has_mqtt_broker
            || topic.trim().is_empty()
            || topic.contains(['#', '+', '\0'])
            || topic.len() > usize::from(u16::MAX))
    {
        errors.push(ValidationError {
            what: crate::error::E_CONFIG_INVALID.into(),
            detail: format!("display '{display}' input_lock_topic requires shared scope, a valid MQTT topic name, and an MQTT broker"),
        });
    }
}

fn validate_hooks(
    display_id: &str,
    display: &DisplayConfig,
    has_mqtt_broker: bool,
    errors: &mut Vec<ValidationError>,
) {
    let slots = [
        ("before_release", &display.hooks.before_release),
        ("after_release", &display.hooks.after_release),
        ("before_acquire", &display.hooks.before_acquire),
        ("after_acquire", &display.hooks.after_acquire),
        ("on_observed_loss", &display.hooks.on_observed_loss),
        ("on_observed_gain", &display.hooks.on_observed_gain),
        ("on_wake", &display.hooks.on_wake),
    ];
    if display.hooks.timeout < Duration::from_millis(100) {
        errors.push(ValidationError {
            what: crate::error::E_CONFIG_INVALID.into(),
            detail: format!(
                "display '{display_id}' hooks.timeout {:?} is below the minimum of 100ms",
                display.hooks.timeout
            ),
        });
    }
    if display.hooks.timeout > defaults::HOOK_TOTAL_TIMEOUT {
        errors.push(ValidationError {
            what: crate::error::E_CONFIG_INVALID.into(),
            detail: format!(
                "display '{display_id}' hooks.timeout exceeds the maximum of {:?}",
                defaults::HOOK_TOTAL_TIMEOUT
            ),
        });
    }
    for (slot, actions) in slots {
        if display.scope != DisplayScope::Shared && !actions.is_empty() {
            errors.push(ValidationError {
                what: crate::error::E_CONFIG_INVALID.into(),
                detail: format!("display '{display_id}' has hooks but is not shared"),
            });
        }
        for (index, action) in actions.iter().enumerate() {
            validate_hook_action(
                display_id,
                slot,
                index,
                action,
                display.hooks.timeout,
                has_mqtt_broker,
                errors,
            );
        }
    }
}

fn validate_hook_action(
    display_id: &str,
    slot: &str,
    index: usize,
    action: &HookAction,
    total_timeout: Duration,
    has_mqtt_broker: bool,
    errors: &mut Vec<ValidationError>,
) {
    if action.skip_if_display_awake && !cfg!(target_os = "macos") {
        errors.push(ValidationError {
            what: crate::error::E_CONFIG_INVALID.into(),
            detail: format!(
                "display '{display_id}' hooks.{slot}[{index}] skip_if_display_awake is macOS-only"
            ),
        });
    }
    if action.command.is_some() == action.mqtt.is_some() {
        errors.push(ValidationError {
            what: crate::error::E_CONFIG_INVALID.into(),
            detail: format!("display '{display_id}' hooks.{slot}[{index}] must set exactly one of command or mqtt"),
        });
    }
    if action.command.as_ref().is_some_and(Vec::is_empty) {
        errors.push(ValidationError {
            what: crate::error::E_CONFIG_INVALID.into(),
            detail: format!(
                "display '{display_id}' hooks.{slot}[{index}] command argv must not be empty"
            ),
        });
    }
    if action.mqtt.is_some() && !has_mqtt_broker {
        errors.push(ValidationError {
            what: crate::error::E_CONFIG_INVALID.into(),
            detail: format!("display '{display_id}' hooks.{slot}[{index}] mqtt action requires a configured MQTT broker"),
        });
    }
    if action.timeout < Duration::from_millis(100) {
        errors.push(ValidationError {
            what: crate::error::E_CONFIG_INVALID.into(),
            detail: format!("display '{display_id}' hooks.{slot}[{index}] timeout {:?} is below the minimum of 100ms", action.timeout),
        });
    }
    if action.timeout > total_timeout {
        errors.push(ValidationError {
            what: crate::error::E_CONFIG_INVALID.into(),
            detail: format!(
                "display '{display_id}' config key 'displays.{display_id}.hooks.{slot}[{index}].timeout' value {:?} exceeds aggregate config key 'displays.{display_id}.hooks.timeout' bound {:?} (default {:?})",
                action.timeout,
                total_timeout,
                defaults::HOOK_TOTAL_TIMEOUT
            ),
        });
    }
}

/// Validate a single rule: zone exists, displays exist, valid inhibitors, sane
/// durations.
fn validate_rule(
    rule_id: &str,
    rc: &super::schema::RuleConfig,
    zone_names: &HashSet<&str>,
    displays: &indexmap::IndexMap<String, super::schema::DisplayConfig>,
    errors: &mut Vec<ValidationError>,
) {
    if !zone_names.contains(rc.zone.as_str()) {
        errors.push(ValidationError {
            what: "rule references unknown zone".into(),
            detail: format!("rule '{rule_id}' references unknown zone '{}'", rc.zone),
        });
    }

    for display in &rc.displays {
        if !displays.contains_key(display.as_str()) {
            errors.push(ValidationError {
                what: "rule references unknown display".into(),
                detail: format!("rule '{rule_id}' references unknown display '{display}'"),
            });
        }
    }

    // Valid inhibitor names.
    for inhibitor in &rc.inhibitors {
        if !VALID_INHIBITORS.contains(&inhibitor.as_str()) {
            errors.push(ValidationError {
                what: "unknown inhibitor".into(),
                detail: format!(
                    "rule '{rule_id}' uses unknown inhibitor '{inhibitor}' (valid: {VALID_INHIBITORS:?})"
                ),
            });
        }
    }

    if rc.blank_when_idle
        && !rc
            .inhibitors
            .iter()
            .any(|kind| kind == crate::rules::INHIBITOR_USER_ACTIVITY)
    {
        errors.push(ValidationError {
            what: "blank_when_idle requires user-activity".into(),
            detail: format!("add 'user-activity' to rules.{rule_id}.inhibitors"),
        });
    }

    // Duration sanity.
    if rc.wake_retry_interval.as_secs() == 0 {
        errors.push(ValidationError {
            what: "invalid duration".into(),
            detail: format!("rule '{rule_id}' wake_retry_interval must be > 0"),
        });
    }
    if rc.activity_poll_interval.as_secs() == 0 {
        errors.push(ValidationError {
            what: "invalid duration".into(),
            detail: format!("rule '{rule_id}' activity_poll_interval must be > 0"),
        });
    }
}

// ── Known-config-path accessor ─────────────────────────────────────────────────

/// Check whether `path` is structurally valid per the known-key tree.
///
/// Collection levels (`sensors`, `zones`, `displays`, `rules`) accept any
/// dynamic-ID segment.  Array-of-tables keys (`source`, `ladder`) accept
/// an all-digit index segment before their child keys.  Empty paths return
/// `false`.
///
/// This is a pure structural check — editability is handled by a separate
/// allowlist (Task 2).
#[must_use]
pub fn is_known_config_path(path: &[&str]) -> bool {
    if path.is_empty() {
        return false;
    }
    check_valid(&mut Vec::new(), path)
}

/// Does `parent` end with an array-of-tables key whose entries carry
/// child keys?  Currently `ladder` (under `displays.<id>.ladder`) and
/// `source` (under `displays.<id>.screensaver.source`) are the only
/// array-of-tables keys in the M1 schema.
///
/// Kept next to [`KNOWN_KEYS`] so the name list is grep-stable and
/// trivially auditable.
///
/// Suffix-matched name subset of [`STRUCTURAL_RESERVED_NAMES`] consumed
/// here — only `"ladder"`/`"source"` (P10 — its own const, not shared with
/// [`is_weights_level`] or [`is_passthrough_data_key`]).
const ARRAY_OF_TABLES_PARENT_NAMES: &[&str] = &["ladder", "source"];

fn is_array_of_tables_parent(parent: &[&str]) -> bool {
    matches!(parent, [_, .., last] if ARRAY_OF_TABLES_PARENT_NAMES.contains(last))
}

/// Recursive helper: `parent` is the path consumed so far;
/// `remaining` is the path tail to validate.
fn check_valid<'a>(parent: &mut Vec<&'a str>, remaining: &[&'a str]) -> bool {
    if remaining.is_empty() {
        // All segments were consumed — the path is valid.
        return true;
    }

    let segment = remaining[0];
    let rest = &remaining[1..];
    let allowed = known_keys_for_path(parent);

    // A key must be known unless the table accepts user-defined IDs.
    if allowed.contains(&segment) || is_collection_level(parent) || is_weights_level(parent) {
        parent.push(segment);
        let valid = check_valid(parent, rest);
        parent.pop();
        if valid {
            return true;
        }
    }

    // Array indices do not change the path in the key pattern.
    is_array_of_tables_parent(parent)
        && segment.chars().all(|c| c.is_ascii_digit())
        && !segment.is_empty()
        && !rest.is_empty()
        && check_valid(parent, rest)
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[allow(clippy::uninlined_format_args)]
mod tests {
    use super::*;

    #[test]
    fn hook_skip_flag_round_trips_and_defaults_false() {
        let enabled: HookAction =
            toml::from_str("command = ['caffeinate']\nskip_if_display_awake = true").unwrap();
        let defaulted: HookAction = toml::from_str("command = ['caffeinate']").unwrap();
        assert!(enabled.skip_if_display_awake);
        assert!(!defaulted.skip_if_display_awake);
        let encoded = toml::to_string(&enabled).unwrap();
        assert!(encoded.contains("skip_if_display_awake = true"));
        assert!(
            !toml::to_string(&defaulted)
                .unwrap()
                .contains("skip_if_display_awake")
        );
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn skip_if_display_awake_rejected_off_macos() {
        let action: HookAction =
            toml::from_str("command = ['caffeinate']\nskip_if_display_awake = true").unwrap();
        let mut errors = Vec::new();
        validate_hook_action(
            "panel",
            "before_acquire",
            0,
            &action,
            Duration::from_secs(30),
            false,
            &mut errors,
        );
        assert!(
            errors
                .iter()
                .any(|e| e.what == crate::error::E_CONFIG_INVALID
                    && e.detail.contains("skip_if_display_awake")
                    && e.detail.contains("macOS-only")),
            "{errors:?}"
        );
        let value: toml::Value = toml::from_str("[displays.panel.hooks]\nbefore_acquire = [{ command = ['caffeinate'], skip_if_display_awake = true }]").unwrap();
        assert_eq!(collect_unknown_keys(&value), Vec::<UnknownKey>::new());
    }
    use crate::config::DaemonConfig;
    use crate::config::MqttCredential;
    use crate::config::PublishConfig;
    use crate::config::Strictness;
    use crate::config::defaults;
    use crate::config::schema::{RuleConfig, ZoneConfig};
    use crate::types::BlankMode;
    use indexmap::IndexMap;
    use std::path::Path;

    // ── Unknown-key detection ──────────────────────────────────────────────

    #[test]
    fn dotted_ids_keep_strict_unknown_key_checks() {
        let display =
            "[displays.'desk.left']\ncontrollers = ['ddcci']\nblank_mode = 'brightness_zero'\n";
        for (tables, typo, path) in [
            (
                "[sensors.'desk.left']\ntype = 'mqtt'\nbroker_url = 'tcp://localhost:1883'\ntopic = 'desk'\n".to_string(),
                "topci",
                "sensors.desk.left.topci",
            ),
            (
                display.to_string(),
                "outpt",
                "displays.desk.left.outpt",
            ),
            (
                format!("{display}[displays.'desk.left'.screensaver]\n"),
                "scalee_mode",
                "displays.desk.left.screensaver.scalee_mode",
            ),
        ] {
            let raw = format!("config_version = 1\n{tables}");
            load_str_strict(&raw).expect("valid dotted ID must still load");
            let with_typo = format!("{raw}{typo} = 'typo'\n");
            assert!(
                matches!(load_str_strict(&with_typo), Err(crate::error::DormantError::ConfigUnknownKey { key_path }) if key_path == path),
                "strict mode must reject {path}"
            );
            let (_, warnings) = load_str(&with_typo).expect("lenient mode must still load");
            assert!(warnings.iter().any(|warning| warning.key_path == path));
        }
        assert!(is_known_config_path(&["sensors", "desk.left", "topic"]));
        assert!(is_known_config_path(&[
            "displays",
            "desk.left",
            "screensaver",
            "source",
            "0",
            "path"
        ]));
    }

    #[test]
    fn collect_unknown_keys_finds_typo_in_rule() {
        let toml_str = r#"
config_version = 1

[rules.office]
zone = "office"
gracee_period = "60s"
"#;
        let value: toml::Value = toml::from_str(toml_str).unwrap();
        let unknown = collect_unknown_keys(&value);
        assert_ne!(unknown, Vec::<UnknownKey>::new());
        assert!(
            unknown.iter().any(|u| u.key_path.contains("gracee_period")),
            "expected gracee_period to be flagged, got {:?}",
            unknown.iter().map(|u| &u.key_path).collect::<Vec<_>>()
        );
    }

    #[test]
    fn collect_unknown_keys_accepts_valid_config() {
        let toml_str = include_str!("../../tests/fixtures/config/valid_full.toml");
        let value: toml::Value = toml::from_str(toml_str).unwrap();
        let unknown = collect_unknown_keys(&value);
        assert!(
            unknown.is_empty(),
            "expected no unknown keys, got {:?}",
            unknown
        );
    }

    #[test]
    fn collect_unknown_keys_accepts_scale_mode_in_screensaver() {
        let toml_str = r#"
config_version = 1

[displays.d1]
controllers = ["kwin-dpms"]
blank_mode = "power_off"

[displays.d1.screensaver]
trigger = "vacancy"
scale_mode = "fill"
[[displays.d1.screensaver.source]]
path = "/tmp/img.png"
"#;
        let value: toml::Value = toml::from_str(toml_str).unwrap();
        let unknown = collect_unknown_keys(&value);
        assert!(
            unknown.is_empty(),
            "scale_mode must be a known key under displays..screensaver, \
             got unknown: {:?}",
            unknown.iter().map(|u| &u.key_path).collect::<Vec<_>>()
        );
    }

    #[test]
    fn collect_unknown_keys_flags_typo_in_screensaver_scale_mode() {
        let toml_str = r#"
config_version = 1

[displays.d1]
controllers = ["kwin-dpms"]
blank_mode = "power_off"

[displays.d1.screensaver]
trigger = "vacancy"
scalee_mode = "fill"
[[displays.d1.screensaver.source]]
path = "/tmp/img.png"
"#;
        let value: toml::Value = toml::from_str(toml_str).unwrap();
        let unknown = collect_unknown_keys(&value);
        assert!(
            unknown.iter().any(|u| u.key_path.contains("scalee_mode")),
            "expected scalee_mode to be flagged under the screensaver path, got {:?}",
            unknown.iter().map(|u| &u.key_path).collect::<Vec<_>>()
        );
    }

    // ── load_config ────────────────────────────────────────────────────────

    #[test]
    fn load_config_strict_rejects_unknown_key() {
        let dir = std::env::temp_dir().join("dormant-test-load-config");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("unknown_key.toml");
        std::fs::write(
            &path,
            r#"
config_version = 1

[rules.office]
zone = "office"
displays = ["main_monitor"]
gracee_period = "60s"
"#,
        )
        .unwrap();

        let result = crate::config::load_config(&path, Strictness::Strict);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("gracee_period"),
            "expected error mentioning gracee_period, got: {err}"
        );
    }

    #[test]
    fn load_config_warn_collects_unknown_keys() {
        let dir = std::env::temp_dir().join("dormant-test-load-warn");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("unknown_key.toml");
        std::fs::write(
            &path,
            r#"
config_version = 1

[rules.office]
zone = "office"
displays = ["main_monitor"]
gracee_period = "60s"
"#,
        )
        .unwrap();

        let result = crate::config::load_config(&path, Strictness::Warn).unwrap();
        assert_eq!(result.1.len(), 1);
        assert!(result.1[0].key_path.contains("gracee_period"));
    }

    #[test]
    fn load_config_rejects_version_2() {
        let dir = std::env::temp_dir().join("dormant-test-version");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("version2.toml");
        std::fs::write(&path, "config_version = 2\n").unwrap();

        let result = crate::config::load_config(&path, Strictness::Strict);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("unsupported config_version")
        );
    }

    // ── load_credentials ──────────────────────────────────────────────────

    #[test]
    fn load_credentials_missing_file_returns_default() {
        let path = Path::new("/tmp/dormant-nonexistent-creds.toml");
        let creds = crate::config::load_credentials(path).unwrap();
        assert!(creds.ha_token.is_none());
        assert_eq!(creds.samsung, IndexMap::<String, String>::new());
    }

    #[cfg(unix)]
    #[test]
    fn load_credentials_rejects_world_readable_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join("dormant-test-creds-perms");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("creds.toml");
        std::fs::write(&path, "").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let result = crate::config::load_credentials(&path);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("unsafe permissions")
        );
    }

    #[cfg(unix)]
    #[test]
    fn load_credentials_accepts_600_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join("dormant-test-creds-ok");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("creds.toml");
        std::fs::write(&path, "ha_token = \"test-token\"\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let creds = crate::config::load_credentials(&path).unwrap();
        assert_eq!(creds.ha_token.as_deref(), Some("test-token"));
    }

    // ── validate ───────────────────────────────────────────────────────────

    #[test]
    fn ha_sensor_requires_ha_token() {
        let cfg: Config = toml::from_str(
            "config_version = 1\n[sensors.desk]\ntype = 'ha'\nurl = 'ws://localhost:8123/api/websocket'\nentity = 'binary_sensor.desk'\n",
        )
        .unwrap();
        let errors = validate(&cfg, &test_capabilities(), &Credentials::default());
        assert!(
            errors.iter().any(|error| error.what == "missing credential"
                && error.detail.contains("sensor 'desk'")
                && error.detail.contains("ha_token")),
            "HA sensor without ha_token must be rejected: {errors:?}"
        );
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        assert!(
            errors.is_empty(),
            "configured HA token must validate: {errors:?}"
        );
    }

    #[test]
    fn array_key_names_are_reserved_for_sensor_and_display_ids() {
        for id in ["source", "ladder"] {
            let errors = validate_str(&format!(
                "config_version = 1\n[sensors.{id}]\ntype = 'mqtt'\nbroker_url = 'tcp://localhost:1883'\ntopic = 'desk'\n[displays.{id}]\ncontrollers = ['ddcci']\nblank_mode = 'brightness_zero'\n"
            ));
            for kind in ["sensor", "display"] {
                assert!(
                    errors.iter().any(|error| error.what == "E_CONFIG_INVALID"
                        && error.detail.contains(&format!("{kind} '{id}'"))
                        && error.detail.contains("reserved")),
                    "reserved {kind} ID '{id}' must be rejected: {errors:?}"
                );
            }
        }
    }

    fn test_capabilities() -> HashMap<String, Vec<BlankMode>> {
        HashMap::from([
            ("kwin-dpms".into(), vec![BlankMode::PowerOff]),
            (
                "ddcci".into(),
                vec![BlankMode::BrightnessZero, BlankMode::PowerOff],
            ),
            (
                "samsung-tizen".into(),
                vec![
                    BlankMode::ScreenOffAudioOn,
                    BlankMode::BrightnessZero,
                    BlankMode::PowerOff,
                ],
            ),
            ("ha-passthrough".into(), vec![]),
            ("command".into(), vec![]),
            ("macos-gamma-black".into(), vec![BlankMode::BrightnessZero]),
            ("macos-display-sleep".into(), vec![BlankMode::PowerOff]),
        ])
    }

    fn test_creds() -> Credentials {
        Credentials {
            ha_token: Some("test-ha-token".into()),
            samsung: IndexMap::from([("192.168.1.50".into(), "test-samsung-token".into())]),
            mqtt: IndexMap::new(),
        }
    }

    /// Write `toml` to a fresh tempfile and load it via [`crate::config::load_config`]
    /// in [`Strictness::Warn`] mode. Shared helper for config tests
    /// that need real unknown-key-walk behavior (not just `toml::from_str`).
    fn load_str(
        toml: &str,
    ) -> Result<(Config, Vec<super::super::schema::Warning>), crate::error::DormantError> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, toml).unwrap();
        crate::config::load_config(&path, Strictness::Warn)
    }

    /// Same as [`load_str`] but in [`Strictness::Strict`] mode — the first
    /// unknown key becomes a hard error instead of a warning.
    fn load_str_strict(
        toml: &str,
    ) -> Result<(Config, Vec<super::super::schema::Warning>), crate::error::DormantError> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, toml).unwrap();
        crate::config::load_config(&path, Strictness::Strict)
    }

    /// Parse `toml` directly (no unknown-key walk) and run cross-reference
    /// [`validate`] against it with the standard test capabilities/creds
    /// fixtures.
    fn validate_str(toml: &str) -> Vec<ValidationError> {
        let cfg: Config = toml::from_str(toml).unwrap();
        validate_with_input_source_readers(
            &cfg,
            &test_capabilities(),
            &HashSet::from(["ddcci".to_string()]),
            &test_creds(),
        )
    }

    // (dead test functions removed — the validated fields no longer exist)

    #[test]
    fn input_lock_rejects_private_scope_and_unrecognized_read_code() {
        let cfg = |scope, extra| {
            format!(
                "config_version = 1\n[displays.panel]\ncontrollers = ['ddcci']\nblank_mode = 'brightness_zero'\nscope = '{scope}'\ninput_lock = 16\n{extra}"
            )
        };
        for (scope, extra) in [("private", ""), ("shared", "shared_input_code = 15")] {
            let errors = validate_str(&cfg(scope, extra));
            assert!(
                errors
                    .iter()
                    .any(|error| error.detail.contains("input_lock")),
                "invalid input_lock must be rejected for {scope}: {errors:?}"
            );
        }
        assert!(
            load_str_strict(&cfg("shared", "shared_input_code = 16")).is_ok(),
            "valid input_lock must load in strict mode"
        );
    }

    #[test]
    fn kvm_shared_displays_may_reuse_input_codes() {
        let displays = |second_code| {
            format!(
                "[displays.left]\ncontrollers = [\"ddcci\"]\nscope = \"shared\"\nshared_input_code = 1\nblank_mode = \"power_off\"\n\n[displays.right]\ncontrollers = [\"ddcci\"]\nscope = \"shared\"\nshared_input_code = {second_code}\nblank_mode = \"power_off\"\n"
            )
        };
        let errors = validate_str(&format!("config_version = 1\n{}", displays(1)));
        assert!(
            !errors.iter().any(|error| error
                .detail
                .contains("duplicates a local shared_input_code")),
            "input codes are scoped to their display; conflicts are denied at claim time: {errors:?}"
        );
        let errors = validate_str(&format!("config_version = 1\n{}", displays(2)));
        assert!(
            !errors.iter().any(|error| error
                .detail
                .contains("duplicates a local shared_input_code")),
            "distinct shared input codes must pass: {errors:?}"
        );
    }

    #[test]
    fn kvm_accelerator_grammar_rejects_invalid_hotkeys() {
        let errors = validate_str("config_version = 1\n[keymap]\nclaim_hotkey = \"Meta++F12\"\n");
        assert!(
            errors
                .iter()
                .any(|error| error.what == crate::error::E_CONFIG_INVALID
                    && error.detail.contains("claim_hotkey")
                    && error.detail.contains("not a valid accelerator"))
        );
    }

    #[test]
    fn kvm_hook_fatal_rules_are_enforced() {
        let shared = |hook| {
            format!(
                "config_version = 1\n[displays.main]\ncontrollers = [\"ddcci\"]\nscope = \"shared\"\nshared_input_code = 1\nblank_mode = \"power_off\"\n[displays.main.hooks]\nbefore_release = [{hook}]\n"
            )
        };
        for (hook, fragment) in [
            ("{ command = [] }", "command argv must not be empty"),
            (
                "{ command = [\"true\"], timeout = \"99ms\" }",
                "below the minimum of 100ms",
            ),
            (
                "{ command = [\"true\"], mqtt = { topic = \"x\", payload = \"y\" } }",
                "exactly one of command or mqtt",
            ),
            (
                "{ mqtt = { topic = \"x\", payload = \"y\" } }",
                "mqtt action requires a configured MQTT broker",
            ),
        ] {
            let errors = validate_str(&shared(hook));
            assert!(
                errors
                    .iter()
                    .any(|error| error.what == crate::error::E_CONFIG_INVALID
                        && error.detail.contains(fragment)),
                "hook rule {fragment:?} must be rejected: {errors:?}"
            );
        }
        let errors = validate_str(
            "config_version = 1\n[displays.main]\ncontrollers = [\"ddcci\"]\nblank_mode = \"power_off\"\n[displays.main.hooks]\nbefore_release = [{ command = [\"true\"] }]\n",
        );
        assert!(
            errors
                .iter()
                .any(|error| error.what == crate::error::E_CONFIG_INVALID
                    && error.detail.contains("has hooks but is not shared"))
        );
    }

    #[test]
    fn observed_gain_slot_obeys_hook_rules_and_strict_keys() {
        let prefix = "config_version = 1\n[displays.main]\ncontrollers = [\"ddcci\"]\nscope = \"shared\"\nshared_input_code = 1\nblank_mode = \"power_off\"\n[displays.main.hooks]\n";
        let valid =
            format!("{prefix}on_observed_gain = [{{ command = [\"true\"], timeout = \"5s\" }}]\n");
        let cfg = load_str_strict(&valid).expect("observed gain must be a known slot");
        assert_eq!(cfg.0.displays["main"].hooks.on_observed_gain.len(), 1);
        let invalid = format!("{prefix}on_observed_gain = [{{ command = [] }}]\n");
        let errors = validate_str(&invalid);
        assert!(
            errors
                .iter()
                .any(|e| e.detail.contains("command argv must not be empty")),
            "{errors:?}"
        );
    }

    #[test]
    fn on_wake_slot_obeys_hook_rules_and_strict_keys() {
        let prefix = "config_version = 1\n[displays.main]\ncontrollers = [\"ddcci\"]\nscope = \"shared\"\nshared_input_code = 1\nblank_mode = \"power_off\"\n[displays.main.hooks]\n";
        let valid = format!(
            "{prefix}on_wake = [{{ command = [\"kscreen-doctor\", \"--dpms\", \"on\"], timeout = \"5s\" }}]\n"
        );
        let cfg = load_str_strict(&valid).expect("on_wake must be a known slot");
        assert_eq!(cfg.0.displays["main"].hooks.on_wake.len(), 1);
        let invalid = format!("{prefix}on_wake = [{{ command = [] }}]\n");
        let errors = validate_str(&invalid);
        assert!(
            errors
                .iter()
                .any(|e| e.detail.contains("command argv must not be empty")),
            "{errors:?}"
        );
    }

    #[test]
    fn kvm_hook_action_timeout_error_names_config_key_bound_and_default() {
        let errors = validate_str(
            "config_version = 1\n[displays.main]\ncontrollers = [\"ddcci\"]\nscope = \"shared\"\nshared_input_code = 1\nblank_mode = \"power_off\"\n[displays.main.hooks]\ntimeout = \"1s\"\nbefore_acquire = [{ command = [\"true\"], timeout = \"2s\" }]\n",
        );
        assert!(
            errors
                .iter()
                .any(|error| error.what == crate::error::E_CONFIG_INVALID
                    && error
                        .detail
                        .contains("displays.main.hooks.before_acquire[0].timeout")
                    && error
                        .detail
                        .contains("exceeds aggregate config key 'displays.main.hooks.timeout'")
                    && error.detail.contains("bound 1s")
                    && error.detail.contains("default 90s")),
            "per-action timeout above the total hook timeout must be rejected: {errors:?}"
        );
    }

    #[test]
    fn kvm_hook_total_timeout_is_known_in_strict_mode() {
        let result = load_str_strict(
            "config_version = 1\n[displays.main]\ncontrollers = [\"ddcci\"]\nscope = \"shared\"\nshared_input_code = 1\nblank_mode = \"power_off\"\n[displays.main.hooks]\ntimeout = \"1s\"\nbefore_release = []\n",
        );
        assert!(
            result.is_ok(),
            "hooks.timeout must be accepted by strict unknown-key validation: {result:?}"
        );
    }

    #[test]
    fn kvm_hook_total_timeout_must_not_exceed_client_bound() {
        let errors = validate_str(
            "config_version = 1\n[displays.main]\ncontrollers = [\"ddcci\"]\nscope = \"shared\"\nshared_input_code = 1\nblank_mode = \"power_off\"\n[displays.main.hooks]\ntimeout = \"91s\"\nbefore_release = []\n",
        );
        assert!(
            errors
                .iter()
                .any(|error| error.what == crate::error::E_CONFIG_INVALID
                    && error.detail.contains("hooks.timeout exceeds the maximum")),
            "the total hook timeout must preserve the IPC client's ceiling: {errors:?}"
        );
    }

    #[test]
    fn mqtt_hook_accepts_publish_broker_without_sensor_broker() {
        let errors = validate_str(
            "config_version = 1\n[publish]\nbroker_url = \"tcp://publish.example:1883\"\n[displays.main]\ncontrollers = [\"ddcci\"]\nscope = \"shared\"\nshared_input_code = 1\nblank_mode = \"power_off\"\n[displays.main.hooks]\nbefore_release = [{ mqtt = { topic = \"hooks/topic\", payload = \"on\" } }]\n",
        );
        assert!(
            !errors.iter().any(|error| error
                .detail
                .contains("mqtt action requires a configured MQTT broker")),
            "publish broker should satisfy mqtt hook validation: {errors:?}"
        );
    }

    #[test]
    fn mqtt_hook_without_any_broker_is_rejected() {
        let errors = validate_str(
            "config_version = 1\n[displays.main]\ncontrollers = [\"ddcci\"]\nscope = \"shared\"\nshared_input_code = 1\nblank_mode = \"power_off\"\n[displays.main.hooks]\nbefore_release = [{ mqtt = { topic = \"hooks/topic\", payload = \"on\" } }]\n",
        );
        assert!(
            errors.iter().any(|error| error
                .detail
                .contains("mqtt action requires a configured MQTT broker")),
            "mqtt hook without a broker must be rejected: {errors:?}"
        );
    }

    #[test]
    fn kvm_hook_unknown_slot_is_rejected_in_strict_mode() {
        let result = load_str_strict(
            "config_version = 1\n[displays.main]\ncontrollers = [\"ddcci\"]\nscope = \"shared\"\nshared_input_code = 1\nblank_mode = \"power_off\"\n[displays.main.hooks]\nbefore_release = []\nafter_release = []\nbefore_acquire = []\nafter_acquire = []\nafter_acquiree = []\n",
        );
        assert!(
            result.is_err(),
            "unknown hook slots must fail strict parsing"
        );
    }

    // ── [publish] config contract (issue #105) ─────────────────────────────────

    #[test]
    fn publish_config_defaults_when_section_absent() {
        let cfg: Config = toml::from_str("config_version = 1\n").unwrap();
        assert!(!cfg.publish.enabled);
        assert!(cfg.publish.broker_url.is_none());
        assert_eq!(cfg.publish.base_topic, defaults::PUBLISH_BASE_TOPIC);
        assert_eq!(
            cfg.publish.discovery_prefix,
            defaults::PUBLISH_DISCOVERY_PREFIX
        );
        // instance_id falls back to $HOSTNAME or, when unset, the literal
        // `dormant`. The contract's deterministic fallback must hold.
        let expected = std::env::var("HOSTNAME")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| defaults::PUBLISH_INSTANCE_ID_FALLBACK.to_string());
        assert_eq!(cfg.publish.instance_id, expected);
    }

    #[test]
    fn publish_config_defaults_when_section_empty() {
        let cfg: Config = toml::from_str("config_version = 1\n[publish]\n").unwrap();
        assert!(!cfg.publish.enabled);
        assert_eq!(cfg.publish, PublishConfig::default());
    }

    #[test]
    fn publish_config_explicit_enabled_with_broker_parses() {
        let cfg: Config = toml::from_str(
            "config_version = 1\n[publish]\nenabled = true\nbroker_url = \"tcp://h:1883\"\n",
        )
        .unwrap();
        assert!(cfg.publish.enabled);
        assert_eq!(cfg.publish.broker_url.as_deref(), Some("tcp://h:1883"));
    }

    #[test]
    fn publish_config_overrides_take_effect() {
        let cfg: Config = toml::from_str(
            "config_version = 1\n[publish]\nenabled = true\nbroker_url = \"tcp://h:1883\"\nbase_topic = \"dormant-prod\"\ndiscovery_prefix = \"ha\"\ninstance_id = \"office-pc\"\n",
        )
        .unwrap();
        assert_eq!(cfg.publish.base_topic, "dormant-prod");
        assert_eq!(cfg.publish.discovery_prefix, "ha");
        assert_eq!(cfg.publish.instance_id, "office-pc");
    }

    #[test]
    fn publish_config_disabled_does_not_require_broker_url() {
        // When enabled = false, broker_url is irrelevant. The validator must
        // not complain about its absence.
        let cfg: Config =
            toml::from_str("config_version = 1\n[publish]\nenabled = false\n").unwrap();
        let errors = validate_with_input_source_readers(
            &cfg,
            &test_capabilities(),
            &HashSet::new(),
            &test_creds(),
        );
        assert!(
            !errors
                .iter()
                .any(|e| e.detail.contains("publish.broker_url")),
            "disabled config must not require broker_url, got: {errors:?}"
        );
    }

    #[test]
    fn publish_config_enabled_missing_broker_url_is_error() {
        let cfg: Config =
            toml::from_str("config_version = 1\n[publish]\nenabled = true\n").unwrap();
        let errors = validate_with_input_source_readers(
            &cfg,
            &test_capabilities(),
            &HashSet::new(),
            &test_creds(),
        );
        assert!(
            errors
                .iter()
                .any(|e| e.what == crate::error::E_CONFIG_INVALID
                    && e.detail
                        .contains("publish.broker_url is required when publish.enabled = true")),
            "expected missing-broker error, got: {errors:?}"
        );
    }

    #[test]
    fn publish_config_enabled_with_empty_broker_url_is_error() {
        let cfg: Config =
            toml::from_str("config_version = 1\n[publish]\nenabled = true\nbroker_url = \"\"\n")
                .unwrap();
        let errors = validate_with_input_source_readers(
            &cfg,
            &test_capabilities(),
            &HashSet::new(),
            &test_creds(),
        );
        assert!(
            errors
                .iter()
                .any(|e| e.what == crate::error::E_CONFIG_INVALID
                    && e.detail.contains("publish.broker_url is set but empty")),
            "expected empty-broker error, got: {errors:?}"
        );
    }

    #[test]
    fn publish_config_enabled_with_garbage_broker_url_is_error() {
        // parse_broker_url surfaces a strict `EmptyHost` error for URLs
        // with no resolvable host. The validator maps the `BrokerUrlError`
        // into an `E_CONFIG_INVALID` validation error containing the
        // grep-stable phrase "is invalid".
        let cfg: Config = toml::from_str(
            "config_version = 1\n[publish]\nenabled = true\nbroker_url = \"tcp://\"\n",
        )
        .unwrap();
        let errors = validate_with_input_source_readers(
            &cfg,
            &test_capabilities(),
            &HashSet::new(),
            &test_creds(),
        );
        assert!(
            errors.iter().any(|e| e.detail.contains("is invalid")),
            "expected E_CONFIG_INVALID with 'is invalid' detail, got: {errors:?}"
        );
    }

    #[test]
    fn publish_config_enabled_with_mqtt_wildcard_in_base_topic_is_error() {
        let cfg: Config = toml::from_str(
            "config_version = 1\n[publish]\nenabled = true\nbroker_url = \"tcp://h:1883\"\nbase_topic = \"dormant/+/test\"\n",
        )
        .unwrap();
        let errors = validate_with_input_source_readers(
            &cfg,
            &test_capabilities(),
            &HashSet::new(),
            &test_creds(),
        );
        assert!(
            errors
                .iter()
                .any(|e| e.detail.contains("publish.base_topic must not contain")),
            "expected wildcard error, got: {errors:?}"
        );
    }

    #[test]
    fn publish_config_known_keys_accepts_all_publish_subkeys() {
        let config = "config_version = 1\n[publish]\nenabled = true\nbroker_url = \"tcp://h:1883\"\nbase_topic = \"dormant\"\ndiscovery_prefix = \"homeassistant\"\ninstance_id = \"office-pc\"\n";
        let value: toml::Value = toml::from_str(config).unwrap();
        assert!(
            collect_unknown_keys(&value).is_empty(),
            "every publish sub-key must be known, got unknown: {:?}",
            collect_unknown_keys(&value)
        );
    }

    #[test]
    fn publish_config_unknown_subkey_is_rejected_in_strict_mode() {
        let result = load_str_strict(
            "config_version = 1\n[publish]\nenabled = true\nbroker_url = \"tcp://h:1883\"\nusername = \"leak\"\n",
        );
        assert!(
            result.is_err(),
            "unknown publish sub-key must fail strict parsing"
        );
    }

    #[test]
    fn publish_config_credential_lookup_uses_exact_broker_url_string() {
        // The publisher must look up creds.mqtt by the EXACT broker URL the
        // operator typed — matching the MQTT sensor convention. A trailing
        // slash, scheme mismatch, or port difference silently misses the
        // lookup. This test pins the lookup contract against a fixture.
        let mut creds = Credentials::default();
        creds.mqtt.insert(
            "tcp://h:1883".into(),
            MqttCredential {
                username: "publisher".into(),
                password: "pw".into(),
            },
        );
        // Exact match.
        assert!(creds.mqtt.contains_key("tcp://h:1883"));
        // Differences that must miss.
        assert!(!creds.mqtt.contains_key("tcp://h:1883/"));
        assert!(!creds.mqtt.contains_key("mqtt://h:1883"));
        assert!(!creds.mqtt.contains_key("tcp://h:1884"));
    }

    #[test]
    fn publish_config_missing_credentials_is_not_an_error() {
        // Anonymous connect is allowed (matching the MQTT sensor convention).
        // The validator must not error on a missing creds entry.
        let cfg: Config = toml::from_str(
            "config_version = 1\n[publish]\nenabled = true\nbroker_url = \"tcp://h:1883\"\n",
        )
        .unwrap();
        let errors = validate_with_input_source_readers(
            &cfg,
            &test_capabilities(),
            &HashSet::new(),
            &Credentials::default(),
        );
        assert!(
            errors.is_empty(),
            "anonymous connect must not error, got: {errors:?}"
        );
    }

    #[test]
    fn publish_config_instance_id_empty_is_error() {
        let cfg: Config = toml::from_str(
            "config_version = 1\n[publish]\nenabled = true\nbroker_url = \"tcp://h:1883\"\ninstance_id = \"\"\n",
        )
        .unwrap();
        let errors = validate_with_input_source_readers(
            &cfg,
            &test_capabilities(),
            &HashSet::new(),
            &test_creds(),
        );
        assert!(
            errors
                .iter()
                .any(|e| e.detail.contains("publish.instance_id must be non-empty")),
            "expected empty instance_id error, got: {errors:?}"
        );
    }

    #[test]
    fn kvm_known_keys_accept_every_new_config_key() {
        let config = "config_version = 1\n[keymap]\nclaim_hotkey = \"Meta+F12\"\n[input_filter]\nignore_devices = [\"*jiggler*\"]\n[coordination]\npoll_interval = \"2s\"\nflap_threshold = 8\nflap_window = \"2m\"\nflap_settle = \"1m\"\nactivity_follow = false\narm_after = \"7s\"\ncooldown = \"3s\"\n[displays.main]\ncontrollers = [\"ddcci\"]\nscope = \"shared\"\nshared_input_code = 1\nblank_mode = \"power_off\"\n[displays.main.hooks]\nbefore_release = [{ command = [\"true\"], timeout = \"100ms\", blocking = true, abort_on_failure = false }]\nafter_release = [{ mqtt = { topic = \"x\", payload = \"y\" } }]\nbefore_acquire = []\nafter_acquire = []\n";
        let value: toml::Value = toml::from_str(config).unwrap();
        assert_eq!(collect_unknown_keys(&value), Vec::<UnknownKey>::new());
    }

    #[test]
    fn shared_input_code_without_write_code_is_backward_compatible() {
        // Configs that set only `shared_input_code` (the pre-split field)
        // must remain valid and behave identically — the write code
        // defaults to the read code when absent.
        let config = "config_version = 1\n[displays.main]\ncontrollers = [\"ddcci\"]\nscope = \"shared\"\nshared_input_code = 15\nblank_mode = \"power_off\"\n";
        let value: toml::Value = toml::from_str(config).unwrap();
        assert_eq!(collect_unknown_keys(&value), Vec::<UnknownKey>::new());
        let cfg: crate::config::Config = toml::from_str(config).unwrap();
        let dc = &cfg.displays["main"];
        assert_eq!(dc.shared_input_code, Some(15));
        assert_eq!(dc.shared_input_write_code, None);
    }

    #[test]
    fn shared_input_write_code_without_read_code_is_invalid() {
        let cfg = crate::config::Config {
            config_version: 1,
            displays: indexmap::IndexMap::from([(
                "main".into(),
                crate::config::DisplayConfig {
                    controllers: vec!["ddcci".into()],
                    scope: crate::config::DisplayScope::Shared,
                    shared_input_code: None,
                    shared_input_write_code: Some(0x15),
                    blank_mode: Some(BlankMode::PowerOff),
                    ..base_display_cfg()
                },
            )]),
            ..valid_full_config()
        };
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        assert!(
            errors
                .iter()
                .any(|error| error.what == crate::error::E_CONFIG_INVALID
                    && error
                        .detail
                        .contains("sets shared_input_write_code without shared_input_code")),
            "expected validation error, got: {:?}",
            errors.iter().map(ToString::to_string).collect::<Vec<_>>()
        );
    }

    #[test]
    fn validate_accepts_valid_full_config() {
        let cfg = valid_full_config();
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        assert!(
            errors.is_empty(),
            "expected no errors, got: {:?}",
            errors.iter().map(ToString::to_string).collect::<Vec<_>>()
        );
    }

    #[test]
    fn validate_detects_unsupported_blank_mode() {
        let mut cfg = valid_full_config();
        // Change tv to use BrightnessZero with a controller chain that
        // doesn't support it.  samsung-tizen now supports BrightnessZero,
        // so we point tv at kwin-dpms (which only supports PowerOff).
        cfg.displays.get_mut("tv").unwrap().controllers = vec!["kwin-dpms".into()];
        cfg.displays.get_mut("tv").unwrap().blank_mode = Some(BlankMode::BrightnessZero);
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        assert!(
            errors.iter().any(|e| e.what == "unsupported blank mode"),
            "expected unsupported blank mode error, got: {:?}",
            errors
        );
    }

    #[test]
    fn validate_detects_zone_cycle() {
        let mut cfg = valid_full_config();
        // Create a cycle: zone a → zone b → zone a
        cfg.zones.insert(
            "a".into(),
            ZoneConfig {
                mode: "any".into(),
                members: vec!["zone:b".into()],
                quorum: None,
                threshold: None,
                weights: IndexMap::new(),
                unavailable_policy: crate::zone::UnavailablePolicy::Present,
            },
        );
        cfg.zones.insert(
            "b".into(),
            ZoneConfig {
                mode: "any".into(),
                members: vec!["zone:a".into()],
                quorum: None,
                threshold: None,
                weights: IndexMap::new(),
                unavailable_policy: crate::zone::UnavailablePolicy::Present,
            },
        );
        // Remove other zones to avoid unrelated errors.
        cfg.zones.shift_remove("office");
        cfg.zones.shift_remove("media");
        cfg.zones.shift_remove("nested");

        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        assert!(
            errors.iter().any(|e| e.detail.contains("cycle")),
            "expected cycle error, got: {:?}",
            errors
        );
    }

    #[test]
    fn validate_detects_rule_with_unknown_display() {
        let mut cfg = valid_full_config();
        cfg.rules.get_mut("office_blank").unwrap().displays = vec!["nonexistent".into()];
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        assert!(
            errors
                .iter()
                .any(|e| e.what == "rule references unknown display"),
            "expected unknown display error, got: {:?}",
            errors
        );
    }

    #[test]
    fn validate_detects_missing_samsung_credential() {
        let cfg = valid_full_config();
        // Remove the samsung credential for the tv's host.
        let creds = Credentials {
            ha_token: Some("test-ha-token".into()),
            samsung: IndexMap::new(), // empty
            mqtt: IndexMap::new(),
        };
        let errors = validate(&cfg, &test_capabilities(), &creds);
        assert!(
            errors
                .iter()
                .any(|e| e.what == "missing credential" && e.detail.contains("192.168.1.50")),
            "expected missing credential error, got: {:?}",
            errors
        );
    }

    #[test]
    fn validate_detects_quorum_without_quorum_key() {
        let mut cfg = valid_full_config();
        cfg.zones.get_mut("office").unwrap().mode = "quorum".into();
        // quorum field is None.
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        assert!(
            errors.iter().any(|e| e.detail.contains("quorum")),
            "expected quorum error, got: {:?}",
            errors
        );
    }

    #[test]
    fn validate_detects_unknown_inhibitor() {
        let mut cfg = valid_full_config();
        cfg.rules.get_mut("office_blank").unwrap().inhibitors = vec!["bogus-inhibitor".into()];
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        assert!(
            errors.iter().any(|e| e.what == "unknown inhibitor"),
            "expected unknown inhibitor error, got: {:?}",
            errors
        );
    }

    #[test]
    fn idle_blank_requires_user_activity_inhibitor() {
        let mut cfg = valid_full_config();
        let rule = cfg.rules.get_mut("office_blank").unwrap();
        assert!(
            !rule.blank_when_idle,
            "existing configs must keep the feature off"
        );
        rule.inhibitors.clear();
        let mut value = toml::Value::try_from(&*rule).unwrap();
        value
            .as_table_mut()
            .unwrap()
            .insert("blank_when_idle".into(), true.into());
        *rule = value.try_into().unwrap();

        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        assert!(
            errors
                .iter()
                .any(|e| e.what == "blank_when_idle requires user-activity"),
            "blank_when_idle without user-activity must give a validation error: {errors:?}"
        );
    }

    // ── [audio] section ──────────────────────────────────────────────────

    #[test]
    fn audio_defaults_accepted_when_section_absent() {
        let errors = validate_str("config_version = 1\n");
        assert!(
            errors.is_empty(),
            "absent [audio] section must validate cleanly, got: {:?}",
            errors.iter().map(ToString::to_string).collect::<Vec<_>>()
        );
    }

    #[test]
    fn audio_defaults_accepted_when_section_empty() {
        let errors = validate_str("config_version = 1\n[audio]\n");
        assert!(
            errors.is_empty(),
            "empty [audio] section must validate cleanly, got: {:?}",
            errors.iter().map(ToString::to_string).collect::<Vec<_>>()
        );
    }

    #[test]
    fn audio_poll_interval_below_floor_rejected() {
        let errors = validate_str("config_version = 1\n[audio]\npoll_interval = \"500ms\"\n");
        assert!(
            errors
                .iter()
                .any(|e| e.what == "E_CONFIG_INVALID" && e.detail.contains("poll_interval")),
            "poll_interval below 1s floor must be rejected, got: {:?}",
            errors
        );
    }

    #[test]
    fn audio_poll_interval_at_floor_accepted() {
        let errors = validate_str("config_version = 1\n[audio]\npoll_interval = \"1s\"\n");
        assert!(
            !errors.iter().any(|e| e.detail.contains("poll_interval")),
            "poll_interval = 1s (the floor) must be accepted, got: {:?}",
            errors
        );
    }

    #[test]
    fn audio_min_active_above_ten_times_poll_interval_rejected() {
        let errors = validate_str(
            "config_version = 1\n[audio]\npoll_interval = \"1s\"\nmin_active = \"11s\"\n",
        );
        assert!(
            errors
                .iter()
                .any(|e| e.what == "E_CONFIG_INVALID" && e.detail.contains("min_active")),
            "min_active > 10x poll_interval must be rejected, got: {:?}",
            errors
        );
    }

    #[test]
    fn audio_min_active_at_ten_times_poll_interval_accepted() {
        let errors = validate_str(
            "config_version = 1\n[audio]\npoll_interval = \"1s\"\nmin_active = \"10s\"\n",
        );
        assert!(
            !errors.iter().any(|e| e.detail.contains("min_active")),
            "min_active == 10x poll_interval (the ceiling) must be accepted, got: {:?}",
            errors
        );
    }

    #[test]
    fn audio_min_active_zero_accepted() {
        let errors = validate_str("config_version = 1\n[audio]\nmin_active = \"0s\"\n");
        assert!(
            !errors.iter().any(|e| e.detail.contains("min_active")),
            "min_active = 0s must be accepted, got: {:?}",
            errors
        );
    }

    #[test]
    fn audio_call_roles_empty_element_rejected() {
        let errors = validate_str("config_version = 1\n[audio]\ncall_roles = [\"\"]\n");
        assert!(
            errors
                .iter()
                .any(|e| e.what == "E_CONFIG_INVALID" && e.detail.contains("call_roles")),
            "empty string in call_roles must be rejected, got: {:?}",
            errors
        );
    }

    #[test]
    fn audio_pw_dump_command_empty_rejected() {
        let errors = validate_str("config_version = 1\n[audio]\npw_dump_command = \"\"\n");
        assert!(
            errors
                .iter()
                .any(|e| e.what == "E_CONFIG_INVALID" && e.detail.contains("pw_dump_command")),
            "empty pw_dump_command must be rejected, got: {:?}",
            errors
        );
    }

    #[test]
    fn audio_playback_roles_empty_list_rejected() {
        // F16 — Some([]) silently disables playback inhibition; reject it.
        let errors = validate_str("config_version = 1\n[audio]\nplayback_roles = []\n");
        assert!(
            errors
                .iter()
                .any(|e| e.what == "E_CONFIG_INVALID" && e.detail.contains("playback_roles")),
            "playback_roles = [] must be rejected (F16), got: {:?}",
            errors
        );
    }

    #[test]
    fn audio_playback_roles_unset_accepted() {
        let errors = validate_str("config_version = 1\n[audio]\n");
        assert!(
            !errors.iter().any(|e| e.detail.contains("playback_roles")),
            "unset playback_roles must be accepted, got: {:?}",
            errors
        );
    }

    #[test]
    fn audio_playback_roles_nonempty_accepted() {
        let errors = validate_str("config_version = 1\n[audio]\nplayback_roles = [\"Movie\"]\n");
        assert!(
            !errors.iter().any(|e| e.detail.contains("playback_roles")),
            "playback_roles = [\"Movie\"] must be accepted, got: {:?}",
            errors
        );
    }

    #[test]
    fn audio_playback_roles_empty_string_element_rejected() {
        let errors = validate_str("config_version = 1\n[audio]\nplayback_roles = [\"\"]\n");
        assert!(
            errors
                .iter()
                .any(|e| e.what == "E_CONFIG_INVALID" && e.detail.contains("playback_roles")),
            "playback_roles = [\"\"] must be rejected, got: {:?}",
            errors
        );
    }

    #[test]
    fn audio_playback_inhibitor_literal_accepted_by_rule_validation() {
        let mut cfg = valid_full_config();
        cfg.rules.get_mut("office_blank").unwrap().inhibitors = vec!["audio-playback".into()];
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        assert!(
            !errors.iter().any(|e| e.what == "unknown inhibitor"),
            "\"audio-playback\" must be a recognized inhibitor literal, got: {:?}",
            errors
        );
    }

    #[test]
    fn call_inhibitor_literal_accepted_by_rule_validation() {
        let mut cfg = valid_full_config();
        cfg.rules.get_mut("office_blank").unwrap().inhibitors = vec!["call".into()];
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        assert!(
            !errors.iter().any(|e| e.what == "unknown inhibitor"),
            "\"call\" must be a recognized inhibitor literal, got: {:?}",
            errors
        );
    }

    #[test]
    fn audio_playback_underscore_typo_still_rejected() {
        let mut cfg = valid_full_config();
        cfg.rules.get_mut("office_blank").unwrap().inhibitors = vec!["audio_playback".into()];
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        assert!(
            errors.iter().any(|e| e.what == "unknown inhibitor"),
            "underscore typo \"audio_playback\" must still be rejected, got: {:?}",
            errors
        );
    }

    #[test]
    fn audio_all_keys_known_in_strict_mode() {
        let toml = "config_version = 1\n\
             [audio]\n\
             poll_interval = \"5s\"\n\
             min_active = \"3s\"\n\
             call_roles = [\"Communication\"]\n\
             playback_roles = [\"Movie\", \"Music\"]\n\
             capture_is_call = false\n\
             pw_dump_command = \"pw-dump\"\n";
        assert!(
            load_str_strict(toml).is_ok(),
            "all [audio] keys must be in KNOWN_KEYS"
        );
    }

    #[test]
    fn audio_unknown_key_rejected_strict() {
        let result = load_str_strict("config_version = 1\n[audio]\nbogus_key = 1\n");
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("audio.bogus_key"),
            "expected error mentioning audio.bogus_key, got: {err}"
        );
    }

    #[test]
    fn audio_unknown_key_warned_in_warn_mode() {
        let (_, warnings) = load_str("config_version = 1\n[audio]\nbogus_key = 1\n").unwrap();
        assert!(
            warnings
                .iter()
                .any(|w| w.key_path.contains("audio.bogus_key")),
            "expected a warning mentioning audio.bogus_key, got: {warnings:?}"
        );
    }

    #[test]
    fn audio_all_keys_known_in_warn_mode_no_warnings() {
        let toml = "config_version = 1\n\
             [audio]\n\
             poll_interval = \"5s\"\n\
             min_active = \"3s\"\n\
             call_roles = [\"Communication\"]\n\
             playback_roles = [\"Movie\", \"Music\"]\n\
             capture_is_call = false\n\
             pw_dump_command = \"pw-dump\"\n";
        let (_, warnings) = load_str(toml).unwrap();
        assert!(
            warnings.is_empty(),
            "all [audio] keys must be recognized, got warnings: {warnings:?}"
        );
    }

    #[test]
    fn valid_inhibitors_round_trips_through_inhibitor_kind_from_config() {
        // P7/P13 — VALID_INHIBITORS must not drift from InhibitorKind::from_config:
        // every literal that maps through from_config to Some(..) must be in
        // VALID_INHIBITORS, and vice versa for the audio/activity literals
        // ("manual-pause" is the one deliberate exception — accepted but unwired).
        for literal in VALID_INHIBITORS {
            if *literal == "manual-pause" {
                assert_eq!(
                    crate::rules::InhibitorKind::from_config(literal),
                    None,
                    "'manual-pause' is accepted-but-unwired and must NOT map to an InhibitorKind"
                );
                continue;
            }
            assert!(
                crate::rules::InhibitorKind::from_config(literal).is_some(),
                "VALID_INHIBITORS literal '{literal}' does not map through \
                 InhibitorKind::from_config — the const recomposition has drifted"
            );
        }
        assert_eq!(
            crate::rules::InhibitorKind::from_config("audio_playback"),
            None,
            "underscore typo must not parse"
        );
    }

    #[test]
    fn validate_detects_empty_zone_members() {
        let mut cfg = valid_full_config();
        cfg.zones.get_mut("office").unwrap().members = vec![];
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        assert!(
            errors.iter().any(|e| e.what == "empty zone"),
            "expected empty zone error, got: {:?}",
            errors
        );
    }

    // ── macOS shared-DDC/CI power-off hazard (issue #126) ─────────────
    //
    // The semantic warning fires whenever a display is configured with the
    // dangerous topology: shared scope + first controller = ddcci + primary
    // blank mode = power_off + power_off_opt_in unset. Setting opt-in true
    // silences it (acknowledgement, NOT a recovery mechanism — see docs).
    //
    // The topology helper is un-gated so tests can exercise it on Linux CI;
    // the warning text names "macOS DDC/CI topology" so the operator can
    // see the hazard is platform-specific. The collector itself takes a
    // `target_is_macos` parameter so a Linux daemon never surfaces the
    // macOS-specific hazard for a host that cannot experience it — tests
    // pass `true` explicitly to exercise the macOS branch on every CI host
    // and pass `false` for the platform-gate negative.

    fn hazardous_shared_ddcci_toml() -> &'static str {
        "config_version = 1\n\
         [displays.shared_oled]\n\
         controllers = [\"ddcci\"]\n\
         scope = \"shared\"\n\
         shared_input_code = 1\n\
         blank_mode = \"power_off\"\n"
    }

    /// Parse `toml` directly into a [`Config`] (no `load_config_from_str`).
    /// Every topology test calls the collector against this Config so the
    /// assertions are platform-independent — only the SINGLE wiring test
    /// at the bottom of this section goes through `load_str` to prove the
    /// live `load_config_from_str` path actually merges the collector
    /// output. Going through `load_str` here would double-count on macOS
    /// (the real path emits + the helper would re-emit) and would fail the
    /// non-macos negative on macOS (the real path emits regardless of the
    /// helper's `false` flag).
    fn parse_for_collector(toml: &str) -> Config {
        toml::from_str::<Config>(toml).expect("test TOML parses into Config")
    }

    /// Wrap the pure collector with an explicit `target_is_macos`. The
    /// pure-function tests pin the topology classifier's behavior; only
    /// the wiring test below trusts `load_str`'s emitted count.
    fn hazard_warnings(cfg: &Config, target_is_macos: bool) -> Vec<super::super::schema::Warning> {
        crate::config::validate::collect_macos_power_off_warnings(cfg, target_is_macos)
    }

    #[test]
    fn power_off_opt_in_hazardous_config_emits_warning() {
        // Direct collector call with `true` — platform-independent: the
        // topology fires 1 warning on every host when the caller opts in.
        let cfg = parse_for_collector(hazardous_shared_ddcci_toml());
        let warnings = hazard_warnings(&cfg, true);
        let hits: Vec<_> = warnings
            .iter()
            .filter(|w| {
                w.key_path.contains("displays.shared_oled") && w.message.contains("unrecoverable")
            })
            .collect();
        assert_eq!(
            hits.len(),
            1,
            "expected exactly one macOS-hazard warning for the shared_oled display, got {}: {:?}",
            warnings.len(),
            warnings
                .iter()
                .map(|w| (&w.key_path, &w.message))
                .collect::<Vec<_>>()
        );
        // Sanity: cross-reference validation runs cleanly on the hazardous
        // config — the warning is semantic, not a validation error.
        let errors = validate_with_input_source_readers(
            &cfg,
            &test_capabilities(),
            &HashSet::from(["ddcci".to_string()]),
            &test_creds(),
        );
        assert!(
            errors.is_empty(),
            "hazardous config must not produce validation errors, got: {:?}",
            errors.iter().map(ToString::to_string).collect::<Vec<_>>()
        );
    }

    #[test]
    fn power_off_opt_in_non_macos_target_does_not_emit_hazard() {
        // Platform-gate negative: with `target_is_macos = false`, the
        // collector must return empty even on the hazardous topology. Name
        // is host-agnostic — this test passes on every host (the gate is a
        // runtime parameter, not an OS-dependent compile gate).
        let cfg = parse_for_collector(hazardous_shared_ddcci_toml());
        let warnings = hazard_warnings(&cfg, false);
        assert!(
            warnings.is_empty(),
            "non-macos target must not emit macOS power-off hazard, got warnings: {:?}",
            warnings
                .iter()
                .map(|w| (&w.key_path, &w.message))
                .collect::<Vec<_>>()
        );
        // The pure classifier is still platform-agnostic — it says
        // "hazardous" regardless of the gate; only emission is gated.
        assert!(
            crate::config::validate::is_macos_power_off_hazard(&cfg.displays["shared_oled"]),
            "the pure classifier must still flag the topology regardless of host"
        );
    }

    // ── Wiring test: load_config_from_str merges the collector output ─────────
    //
    // This is the SINGLE test in the file that exercises the real load
    // path. It is honest on every host because `cfg!(target_os =
    // "macos")` is a compile-time host check — the assert compares against
    // 0 on a non-macOS build and 1 on a macOS build, and the helper does
    // NOT add a second collector call. If load_config_from_str ever emits
    // the hazard twice, this test catches it on macOS (`expected 1, got
    // 2`). If it ever stops emitting on macOS, the assert catches the
    // regression with `expected 1, got 0`.
    #[test]
    fn power_off_opt_in_load_config_wires_collector_with_platform_gate() {
        let (_cfg, warnings) = load_str(hazardous_shared_ddcci_toml())
            .expect("hazardous TOML loads without parse error");
        let hazardous_count = warnings
            .iter()
            .filter(|w| w.message.contains("unrecoverable"))
            .count();
        // `usize::from(cfg!(target_os = "macos"))` is 0 on Linux CI and 1
        // on a macOS daemon — the platform gate is the only source of
        // variance. The wiring assertion verifies BOTH directions: the
        // collector is wired into load_config_from_str AND the platform
        // gate is honoured by that call site.
        assert_eq!(
            hazardous_count,
            usize::from(cfg!(target_os = "macos")),
            "load_config_from_str must emit the hazard iff target = macOS \
             (compiled target = {}); got {} warnings, expected {}",
            if cfg!(target_os = "macos") {
                "macos"
            } else {
                "linux/other"
            },
            hazardous_count,
            usize::from(cfg!(target_os = "macos")),
        );
    }

    #[test]
    fn power_off_opt_in_private_display_no_warning() {
        // scope = "private" is the non-shared case — the hazard depends on
        // the USB-C link dropping under a peer's pull, which only matters
        // for shared panels. A private display must NOT emit the warning.
        let toml = "config_version = 1\n\
             [displays.private_panel]\n\
             controllers = [\"ddcci\"]\n\
             scope = \"private\"\n\
             blank_mode = \"power_off\"\n";
        let cfg = parse_for_collector(toml);
        let warnings = hazard_warnings(&cfg, true);
        assert!(
            !warnings.iter().any(|w| w.message.contains("unrecoverable")),
            "private display must not emit macOS power-off hazard, got warnings: {:?}",
            warnings
                .iter()
                .map(|w| (&w.key_path, &w.message))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn power_off_opt_in_screen_off_audio_on_no_warning() {
        // The hazard is specifically about power_off (a real panel power
        // state change via DDC VCP 0xD6). screen_off_audio_on is a softer
        // mode that doesn't drive the panel standby path that drops the
        // USB-C link — no warning.
        let toml = "config_version = 1\n\
             [displays.shared_oled]\n\
             controllers = [\"ddcci\"]\n\
             scope = \"shared\"\n\
             shared_input_code = 1\n\
             blank_mode = \"screen_off_audio_on\"\n";
        let cfg = parse_for_collector(toml);
        let warnings = hazard_warnings(&cfg, true);
        assert!(
            !warnings.iter().any(|w| w.message.contains("unrecoverable")),
            "screen_off_audio_on primary mode must not emit macOS power-off hazard, got warnings: {:?}",
            warnings
                .iter()
                .map(|w| (&w.key_path, &w.message))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn power_off_opt_in_brightness_zero_no_warning() {
        // Reviewer coverage nit: brightness_zero is also a non-power-off
        // mode (gamma-only black, no panel standby). It must NOT trigger
        // the hazard — it is the audio-safe default for macOS DDC/CI
        // chains that don't need to power-cycle the panel.
        let toml = "config_version = 1\n\
             [displays.shared_oled]\n\
             controllers = [\"ddcci\"]\n\
             scope = \"shared\"\n\
             shared_input_code = 1\n\
             blank_mode = \"brightness_zero\"\n";
        let cfg = parse_for_collector(toml);
        let warnings = hazard_warnings(&cfg, true);
        assert!(
            !warnings.iter().any(|w| w.message.contains("unrecoverable")),
            "brightness_zero primary mode must not emit macOS power-off hazard, got warnings: {:?}",
            warnings
                .iter()
                .map(|w| (&w.key_path, &w.message))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn power_off_opt_in_ladder_resolves_to_power_off_triggers() {
        // Reviewer coverage nit: a display with no literal `blank_mode`
        // but a `ladder` whose first Controller stage is power_off has
        // the same effective primary mode as one with `blank_mode =
        // "power_off"`. The hazard classifier routes through
        // `DisplayConfig::primary_blank_mode()`, which the reviewer
        // verified manually — this test pins the resolution so a
        // refactor of the ladder desugar can't silently drop the hazard.
        let toml = "config_version = 1\n\
             [displays.shared_oled]\n\
             controllers = [\"ddcci\"]\n\
             scope = \"shared\"\n\
             shared_input_code = 1\n\
             ladder = [\n\
                 { kind = \"render_black\", dwell = \"30s\" },\n\
                 { kind = \"power_off\" },\n\
             ]\n";
        let cfg = parse_for_collector(toml);
        let warnings = hazard_warnings(&cfg, true);
        let hits: Vec<_> = warnings
            .iter()
            .filter(|w| {
                w.key_path.contains("displays.shared_oled") && w.message.contains("unrecoverable")
            })
            .collect();
        assert_eq!(
            hits.len(),
            1,
            "ladder resolving primary mode to power_off must trigger the hazard, got warnings: {:?}",
            warnings
                .iter()
                .map(|w| (&w.key_path, &w.message))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn power_off_opt_in_ddcci_fallback_only_no_warning() {
        // The hazard depends on ddcci being the FIRST controller — the
        // controller that actually delivers the blank. A ddcci further down
        // the chain only fires if the earlier controllers failed, in which
        // case the topology has already survived a normal blank first; no
        // warning.
        let toml = "config_version = 1\n\
             [displays.shared_oled]\n\
             controllers = [\"macos-gamma-black\", \"ddcci\"]\n\
             scope = \"shared\"\n\
             shared_input_code = 1\n\
             blank_mode = \"power_off\"\n";
        let cfg = parse_for_collector(toml);
        let warnings = hazard_warnings(&cfg, true);
        assert!(
            !warnings.iter().any(|w| w.message.contains("unrecoverable")),
            "ddcci as a non-first fallback must not emit macOS power-off hazard, got warnings: {:?}",
            warnings
                .iter()
                .map(|w| (&w.key_path, &w.message))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn power_off_opt_in_opt_in_true_no_warning() {
        // Acknowledging the risk (power_off_opt_in = true) silences the
        // warning. The opt-in adds NO recovery — it is an explicit
        // operator attestation that physical recovery has been tested.
        let toml = "config_version = 1\n\
             [displays.shared_oled]\n\
             controllers = [\"ddcci\"]\n\
             scope = \"shared\"\n\
             shared_input_code = 1\n\
             blank_mode = \"power_off\"\n\
             power_off_opt_in = true\n";
        let cfg = parse_for_collector(toml);
        let warnings = hazard_warnings(&cfg, true);
        assert!(
            !warnings.iter().any(|w| w.message.contains("unrecoverable")),
            "power_off_opt_in = true must silence the macOS power-off hazard, got warnings: {:?}",
            warnings
                .iter()
                .map(|w| (&w.key_path, &w.message))
                .collect::<Vec<_>>()
        );
    }

    // ── Screensaver scale_mode validation ────────────────────────────────

    use std::time::Duration;

    use crate::config::schema::{DisplayConfig, ScreensaverConfig, ScreensaverSource};
    use crate::types::{LadderStage, StageKind};

    // ── Ladder on rule-less display ─────────────────────────────────

    #[test]
    fn validate_rejects_ladder_on_ruleless_display() {
        let mut cfg = valid_full_config();
        let ladder = vec![LadderStage {
            kind: StageKind::Controller(BlankMode::PowerOff),
            dwell: Some(Duration::from_secs(5)),
        }];
        // Display with a ladder but NOT referenced by any rule.
        cfg.displays.insert(
            "orphaned".into(),
            DisplayConfig {
                ladder,
                controllers: vec!["ddcci".into()],
                ..base_display_cfg()
            },
        );
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        let ladder_errors: Vec<_> = errors
            .iter()
            .filter(|e| {
                e.what == "E_CONFIG_INVALID"
                    && e.detail.contains("orphaned")
                    && e.detail.contains("ladder")
            })
            .collect();
        assert_eq!(
            ladder_errors.len(),
            1,
            "expected exactly one ladder-without-rule error, got: {:?}",
            errors
                .iter()
                .map(|e| format!("{}: {}", e.what, e.detail))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn validate_accepts_ruleless_display_with_blank_mode() {
        let mut cfg = valid_full_config();
        // Display with blank_mode, empty ladder, not in any rule — valid manual-only.
        cfg.displays.insert(
            "manual_only".into(),
            DisplayConfig {
                blank_mode: Some(BlankMode::PowerOff),
                ladder: vec![],
                controllers: vec!["ddcci".into()],
                ..base_display_cfg()
            },
        );
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        let manual_errors: Vec<_> = errors
            .iter()
            .filter(|e| e.detail.contains("manual_only") && e.detail.contains("ladder"))
            .collect();
        assert!(
            manual_errors.is_empty(),
            "expected no ladder-without-rule error for manual_only, got: {:?}",
            manual_errors.iter().map(|e| &e.detail).collect::<Vec<_>>()
        );
    }

    #[test]
    fn validate_accepts_ruleful_display_with_ladder() {
        let mut cfg = valid_full_config();
        let ladder = vec![LadderStage {
            kind: StageKind::Controller(BlankMode::PowerOff),
            dwell: Some(Duration::from_secs(5)),
        }];
        // Display with ladder AND a rule referencing it.
        cfg.displays.insert(
            "office_tv".into(),
            DisplayConfig {
                ladder,
                controllers: vec!["ddcci".into()],
                ..base_display_cfg()
            },
        );
        cfg.rules.insert(
            "office_tv_rule".into(),
            RuleConfig {
                zone: "office".into(),
                displays: vec!["office_tv".into()],
                grace_period: Duration::from_secs(60),
                min_blank_time: Duration::from_secs(1),
                min_wake_time: Duration::from_secs(1),
                inhibitors: vec![],
                activity_idle_threshold: Duration::from_secs(300),
                blank_when_idle: false,
                activity_poll_interval: Duration::from_secs(5),
                wake_retries: 3,
                wake_retry_backoff: Duration::from_secs(1),
                wake_retry_interval: Duration::from_secs(2),
                input_wake_hold: Duration::from_secs(120),
            },
        );
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        let tv_errors: Vec<_> = errors
            .iter()
            .filter(|e| e.detail.contains("office_tv") && e.detail.contains("ladder"))
            .collect();
        assert!(
            tv_errors.is_empty(),
            "expected no ladder-without-rule error for office_tv, got: {:?}",
            tv_errors.iter().map(|e| &e.detail).collect::<Vec<_>>()
        );
    }

    /// Build a render-eligible display with a `[controller, render_screensaver]`
    /// ladder and the given `scale_mode` value.  Used by the `scale_mode`
    /// validation tests; bypasses TOML parsing for clarity.
    fn display_with_scale_mode(scale_mode: Option<&str>) -> DisplayConfig {
        DisplayConfig {
            controllers: vec!["kwin-dpms".into()],
            blank_mode: None,
            degraded_mode: None,
            ladder: vec![
                LadderStage {
                    kind: StageKind::Controller(BlankMode::PowerOff),
                    dwell: Some(Duration::from_secs(5)),
                },
                LadderStage {
                    kind: StageKind::RenderScreensaver,
                    dwell: Some(Duration::from_secs(10)),
                },
            ],
            screensaver: Some(ScreensaverConfig {
                trigger: "vacancy".into(),
                audio: false,
                prescale_images: true,
                source: vec![ScreensaverSource {
                    path: Some("/tmp/img.png".into()),
                    urls: Vec::new(),
                    recurse: false,
                    shuffle: false,
                    order: None,
                    wear_tag: None,
                    image_duration: None,
                }],
                scale_mode: scale_mode.map(str::to_string),
                transition: None,
                transition_duration: None,
                shift_px: crate::config::defaults::SHIFT_PX,
                shift_interval: crate::config::defaults::SHIFT_INTERVAL,
                wear_temperature: crate::config::defaults::SCREENSAVER_WEAR_TEMPERATURE,
                shift_heat_bias: crate::config::defaults::SCREENSAVER_SHIFT_HEAT_BIAS,
            }),
            output: Some("DP-1".into()),
            ..base_display_cfg()
        }
    }

    /// Minimal `DisplayConfig` "base" with sensible defaults for the non-screensaver
    /// fields.  Override fields via struct-update syntax (`..base_display_cfg()`)
    /// and the rest is filled in.
    fn base_display_cfg() -> DisplayConfig {
        use crate::config::defaults;
        DisplayConfig {
            output_panel: None,
            controllers: Vec::new(),
            scope: crate::config::DisplayScope::Private,
            shared_input_code: None,
            shared_input_write_code: None,
            shared_peer_input_code: None,
            input_lock: None,
            input_lock_topic: None,
            shared_peer_input_write_code: None,
            hooks: crate::config::HookSlots::default(),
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
            command_timeout: defaults::COMMAND_TIMEOUT,
            restore_brightness: defaults::RESTORE_BRIGHTNESS,
            samsung_restore_backlight: defaults::SAMSUNG_RESTORE_BACKLIGHT,
            treat_unreachable_as_blanked: true,
            panel_type: crate::wear::PanelType::default(),
            power_off_opt_in: false,
            compositor_output: None,
            sampling: None,
        }
    }

    // ── Task 7: macos-gamma-black selector validation ──────────────────────
    //
    // Platform-neutral: this validation logic runs on every host regardless
    // of whether `macos-gamma-black` is actually registered on that target
    // (see `dormant_displays::registry::CONTROLLER_TYPES`) — a Linux
    // sandbox can fully exercise these RED-first tests without ever
    // building the macOS FFI layer.

    fn macos_gamma_black_cfg(output: Option<&str>) -> DisplayConfig {
        DisplayConfig {
            controllers: vec!["macos-gamma-black".into()],
            blank_mode: Some(BlankMode::BrightnessZero),
            output: output.map(String::from),
            ..base_display_cfg()
        }
    }

    #[test]
    fn macos_gamma_black_missing_output_is_hard_error() {
        let dc = macos_gamma_black_cfg(None);
        let mut errors = Vec::new();
        validate_display(
            "panel",
            &dc,
            &test_capabilities(),
            &test_creds(),
            &mut errors,
        );
        assert!(
            errors
                .iter()
                .any(|e| e.detail.contains("no 'output' field")),
            "missing output must be a hard error: {errors:?}"
        );
    }

    #[test]
    fn macos_gamma_black_output_without_cg_prefix_is_rejected() {
        let dc = macos_gamma_black_cfg(Some("DP-1"));
        let mut errors = Vec::new();
        validate_display(
            "panel",
            &dc,
            &test_capabilities(),
            &test_creds(),
            &mut errors,
        );
        assert!(
            errors.iter().any(|e| e.detail.contains("must start with")),
            "an output not shaped as 'cg:<uuid>' must be rejected: {errors:?}"
        );
    }

    #[test]
    fn macos_gamma_black_output_empty_uuid_is_rejected() {
        let dc = macos_gamma_black_cfg(Some("cg:"));
        let mut errors = Vec::new();
        validate_display(
            "panel",
            &dc,
            &test_capabilities(),
            &test_creds(),
            &mut errors,
        );
        assert!(
            errors.iter().any(|e| e.detail.contains("empty UUID")),
            "a 'cg:' prefix with no UUID must be rejected: {errors:?}"
        );
    }

    #[test]
    fn macos_gamma_black_output_uppercase_uuid_is_rejected() {
        let dc = macos_gamma_black_cfg(Some("cg:E33E5BF7-0000-0000-0000-000000000000"));
        let mut errors = Vec::new();
        validate_display(
            "panel",
            &dc,
            &test_capabilities(),
            &test_creds(),
            &mut errors,
        );
        assert!(
            errors.iter().any(|e| e.detail.contains("lowercase")),
            "an uppercase UUID must be rejected: {errors:?}"
        );
    }

    #[test]
    fn macos_gamma_black_output_lowercase_uuid_is_accepted() {
        let dc = macos_gamma_black_cfg(Some("cg:e33e5bf7-0000-0000-0000-000000000000"));
        let mut errors = Vec::new();
        validate_display(
            "panel",
            &dc,
            &test_capabilities(),
            &test_creds(),
            &mut errors,
        );
        assert!(
            errors.is_empty(),
            "a well-formed lowercase cg: selector must not error: {errors:?}"
        );
    }

    // ── Task 10: macos-display-sleep global-output validation ─────────────
    //
    // Platform-neutral, same reasoning as the macos-gamma-black block above:
    // this validation logic runs on every host regardless of whether
    // `macos-display-sleep` is actually registered on that target (see
    // `dormant_displays::registry::CONTROLLER_TYPES`).
    //
    // Exact predicate (ratified in
    // `docs/research/2026-07-16-macos-display-selector.md`): `output` must
    // be absent OR the literal string `"all"` — any named selector is a
    // hard error, because this controller is GLOBAL and has no per-display
    // targeting surface at all (unlike macos-gamma-black, which REQUIRES a
    // named `cg:<uuid>` selector — the two controllers are deliberately
    // opposite here, per the plan's "Trap 6").

    fn macos_display_sleep_cfg(output: Option<&str>) -> DisplayConfig {
        DisplayConfig {
            controllers: vec!["macos-display-sleep".into()],
            blank_mode: Some(BlankMode::PowerOff),
            output: output.map(String::from),
            ..base_display_cfg()
        }
    }

    #[test]
    fn macos_display_sleep_fallback_accepts_a_preceding_controller_selector() {
        let dc = DisplayConfig {
            controllers: vec![
                "ddcci".into(),
                "macos-gamma-black".into(),
                "macos-display-sleep".into(),
            ],
            blank_mode: Some(BlankMode::PowerOff),
            output: Some("cg:aabd49bb-0000-0000-0000-000000000000".into()),
            ddc_display: Some("1".into()),
            ..base_display_cfg()
        };
        let mut errors = Vec::new();
        validate_display(
            "panel",
            &dc,
            &test_capabilities(),
            &test_creds(),
            &mut errors,
        );
        assert!(
            errors.is_empty(),
            "the documented macOS fallback chain must accept its shared selector: {errors:?}"
        );
    }

    #[test]
    fn macos_display_sleep_output_absent_is_accepted() {
        let dc = macos_display_sleep_cfg(None);
        let mut errors = Vec::new();
        validate_display(
            "panel",
            &dc,
            &test_capabilities(),
            &test_creds(),
            &mut errors,
        );
        assert!(
            errors.is_empty(),
            "absent output must be accepted for the global fallback: {errors:?}"
        );
    }

    #[test]
    fn macos_display_sleep_output_all_is_accepted() {
        let dc = macos_display_sleep_cfg(Some("all"));
        let mut errors = Vec::new();
        validate_display(
            "panel",
            &dc,
            &test_capabilities(),
            &test_creds(),
            &mut errors,
        );
        assert!(
            errors.is_empty(),
            "the literal \"all\" must be accepted: {errors:?}"
        );
    }

    #[test]
    fn macos_display_sleep_output_named_cg_selector_is_rejected() {
        let dc = macos_display_sleep_cfg(Some("cg:panel"));
        let mut errors = Vec::new();
        validate_display(
            "panel",
            &dc,
            &test_capabilities(),
            &test_creds(),
            &mut errors,
        );
        assert!(
            errors
                .iter()
                .any(|e| e.detail.contains("must be absent or the literal \"all\"")),
            "a named cg: selector must be rejected — this controller has no \
             per-display targeting surface: {errors:?}"
        );
    }

    #[test]
    fn macos_display_sleep_first_in_chain_rejects_named_cg_selector() {
        let dc = DisplayConfig {
            controllers: vec!["macos-display-sleep".into(), "ddcci".into()],
            blank_mode: Some(BlankMode::PowerOff),
            output: Some("cg:panel".into()),
            ..base_display_cfg()
        };
        let mut errors = Vec::new();
        validate_display(
            "panel",
            &dc,
            &test_capabilities(),
            &test_creds(),
            &mut errors,
        );
        assert!(
            errors
                .iter()
                .any(|e| e.detail.contains("must be absent or the literal \"all\"")),
            "a leading global controller must reject a named selector: {errors:?}"
        );
    }

    #[test]
    fn macos_display_sleep_output_connector_name_is_rejected() {
        let dc = macos_display_sleep_cfg(Some("DP-1"));
        let mut errors = Vec::new();
        validate_display(
            "panel",
            &dc,
            &test_capabilities(),
            &test_creds(),
            &mut errors,
        );
        assert!(
            errors
                .iter()
                .any(|e| e.detail.contains("must be absent or the literal \"all\"")),
            "a connector-name output must be rejected: {errors:?}"
        );
    }

    fn config_with_scale_mode(scale_mode: Option<&str>) -> super::super::schema::Config {
        super::super::schema::Config {
            config_version: 1,
            daemon: crate::config::DaemonConfig::default(),
            sensors: IndexMap::new(),
            zones: IndexMap::new(),
            displays: IndexMap::from([("d1".into(), display_with_scale_mode(scale_mode))]),
            rules: IndexMap::new(),
            wear: super::super::schema::WearConfig::default(),
            notifications: super::super::schema::NotificationsConfig::default(),
            watchdog: super::super::schema::WatchdogConfig::default(),
            audio: super::super::schema::AudioConfig::default(),
            coordination: super::super::schema::CoordinationConfig::default(),
            keymap: crate::config::KeymapConfig::default(),
            input_filter: crate::config::InputFilterConfig::default(),
            publish: crate::config::PublishConfig::default(),
        }
    }

    #[test]
    fn validate_accepts_all_four_scale_modes() {
        for sm in ["fill", "fit", "stretch", "center"] {
            let cfg = config_with_scale_mode(Some(sm));
            let errors = validate(&cfg, &test_capabilities(), &test_creds());
            let err_msgs: Vec<String> = errors.iter().map(ToString::to_string).collect();
            assert!(
                !err_msgs.iter().any(|m| m.contains("scale_mode")),
                "scale_mode = '{sm}' must be accepted, got errors: {err_msgs:?}"
            );
        }
    }

    #[test]
    fn validate_accepts_absent_scale_mode() {
        let cfg = config_with_scale_mode(None);
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        let err_msgs: Vec<String> = errors.iter().map(ToString::to_string).collect();
        assert!(
            !err_msgs.iter().any(|m| m.contains("scale_mode")),
            "absent scale_mode must be accepted (renders as Fill), got: {err_msgs:?}"
        );
    }

    #[test]
    fn validate_rejects_unknown_scale_mode() {
        let cfg = config_with_scale_mode(Some("zoom"));
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        assert!(
            errors
                .iter()
                .any(|e| e.what == crate::error::E_SCREENSAVER_SOURCE
                    && e.detail.contains("scale_mode 'zoom'")
                    && e.detail.contains("fill")
                    && e.detail.contains("fit")
                    && e.detail.contains("stretch")
                    && e.detail.contains("center")),
            "expected E_SCREENSAVER_SOURCE error for unknown scale_mode 'zoom' \
             naming the allowed set, got: {:?}",
            errors.iter().map(ToString::to_string).collect::<Vec<_>>()
        );
    }

    #[test]
    fn validate_rejects_miscased_scale_mode() {
        // Case-sensitive parsing — wrong-cased values are unknown.
        let cfg = config_with_scale_mode(Some("Fill"));
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        assert!(
            errors
                .iter()
                .any(|e| e.what == crate::error::E_SCREENSAVER_SOURCE
                    && e.detail.contains("scale_mode 'Fill'")),
            "wrong-cased scale_mode 'Fill' must be rejected, got: {:?}",
            errors.iter().map(ToString::to_string).collect::<Vec<_>>()
        );
    }

    // ── transition validation ────────────────────────────────────────────

    /// Build a render-eligible display with a `[controller, render_screensaver]`
    /// ladder and the given transition / duration.  Used by the transition
    /// tests; bypasses TOML parsing for clarity.
    fn display_with_transition(
        transition: Option<&str>,
        transition_duration: Option<Duration>,
    ) -> DisplayConfig {
        DisplayConfig {
            controllers: vec!["kwin-dpms".into()],
            blank_mode: None,
            degraded_mode: None,
            ladder: vec![
                LadderStage {
                    kind: StageKind::Controller(BlankMode::PowerOff),
                    dwell: Some(Duration::from_secs(5)),
                },
                LadderStage {
                    kind: StageKind::RenderScreensaver,
                    dwell: Some(Duration::from_secs(10)),
                },
            ],
            screensaver: Some(ScreensaverConfig {
                trigger: "vacancy".into(),
                audio: false,
                prescale_images: true,
                source: vec![ScreensaverSource {
                    path: Some("/tmp/img.png".into()),
                    urls: Vec::new(),
                    recurse: false,
                    shuffle: false,
                    order: None,
                    wear_tag: None,
                    image_duration: None,
                }],
                scale_mode: None,
                transition: transition.map(str::to_string),
                transition_duration,
                shift_px: crate::config::defaults::SHIFT_PX,
                shift_interval: crate::config::defaults::SHIFT_INTERVAL,
                wear_temperature: crate::config::defaults::SCREENSAVER_WEAR_TEMPERATURE,
                shift_heat_bias: crate::config::defaults::SCREENSAVER_SHIFT_HEAT_BIAS,
            }),
            output: Some("DP-1".into()),
            ..base_display_cfg()
        }
    }

    fn config_with_transition(
        transition: Option<&str>,
        transition_duration: Option<Duration>,
    ) -> super::super::schema::Config {
        super::super::schema::Config {
            config_version: 1,
            daemon: crate::config::DaemonConfig::default(),
            sensors: IndexMap::new(),
            zones: IndexMap::new(),
            displays: IndexMap::from([(
                "d1".into(),
                display_with_transition(transition, transition_duration),
            )]),
            rules: IndexMap::new(),
            wear: super::super::schema::WearConfig::default(),
            notifications: super::super::schema::NotificationsConfig::default(),
            watchdog: super::super::schema::WatchdogConfig::default(),
            audio: super::super::schema::AudioConfig::default(),
            coordination: super::super::schema::CoordinationConfig::default(),
            keymap: crate::config::KeymapConfig::default(),
            input_filter: crate::config::InputFilterConfig::default(),
            publish: crate::config::PublishConfig::default(),
        }
    }

    #[test]
    fn validate_accepts_both_transition_values() {
        // Both canonical values must be accepted — the validation gate
        // exists ONLY to reject unknown strings.
        for tr in ["crossfade", "none"] {
            let cfg = config_with_transition(Some(tr), None);
            let errors = validate(&cfg, &test_capabilities(), &test_creds());
            let err_msgs: Vec<String> = errors.iter().map(ToString::to_string).collect();
            assert!(
                !err_msgs.iter().any(|m| m.contains("transition")),
                "transition = '{tr}' must be accepted, got errors: {err_msgs:?}"
            );
        }
    }

    #[test]
    fn validate_accepts_absent_transition() {
        let cfg = config_with_transition(None, None);
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        let err_msgs: Vec<String> = errors.iter().map(ToString::to_string).collect();
        assert!(
            !err_msgs.iter().any(|m| m.contains("transition")),
            "absent transition must be accepted (renders as Crossfade), \
             got: {err_msgs:?}"
        );
    }

    #[test]
    fn validate_rejects_unknown_transition() {
        let cfg = config_with_transition(Some("dissolve"), None);
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        assert!(
            errors
                .iter()
                .any(|e| e.what == crate::error::E_SCREENSAVER_SOURCE
                    && e.detail.contains("transition 'dissolve'")
                    && e.detail.contains("crossfade")
                    && e.detail.contains("none")),
            "expected E_SCREENSAVER_SOURCE error for unknown transition 'dissolve' \
             naming the allowed set, got: {:?}",
            errors.iter().map(ToString::to_string).collect::<Vec<_>>()
        );
    }

    #[test]
    fn validate_rejects_miscased_transition() {
        let cfg = config_with_transition(Some("Crossfade"), None);
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        assert!(
            errors
                .iter()
                .any(|e| e.what == crate::error::E_SCREENSAVER_SOURCE
                    && e.detail.contains("transition 'Crossfade'")),
            "wrong-cased transition 'Crossfade' must be rejected, got: {:?}",
            errors.iter().map(ToString::to_string).collect::<Vec<_>>()
        );
    }

    // ── transition_duration bounds ───────────────────────────────────────

    #[test]
    fn validate_accepts_transition_duration_within_bounds() {
        // 100 ms (lower edge) and 10 s (upper edge) plus two interior
        // values — every value in the [100ms, 10s] range must pass.
        let cases = [
            Duration::from_millis(100),
            Duration::from_millis(500),
            Duration::from_secs(1),
            Duration::from_secs(10),
        ];
        for d in cases {
            let cfg = config_with_transition(Some("crossfade"), Some(d));
            let errors = validate(&cfg, &test_capabilities(), &test_creds());
            let err_msgs: Vec<String> = errors.iter().map(ToString::to_string).collect();
            assert!(
                !err_msgs.iter().any(|m| m.contains("transition_duration")),
                "transition_duration = {d:?} must be accepted, got errors: {err_msgs:?}"
            );
        }
    }

    #[test]
    fn validate_rejects_transition_duration_below_minimum() {
        // 50 ms is below the 100 ms floor — must be rejected with a
        // message that names the bound.
        let cfg = config_with_transition(Some("crossfade"), Some(Duration::from_millis(50)));
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        assert!(
            errors.iter().any(|e| {
                e.what == crate::error::E_SCREENSAVER_SOURCE
                    && e.detail.contains("transition_duration")
                    && e.detail.contains("out of range")
                    && e.detail.contains("100ms")
                    && e.detail.contains("10s")
            }),
            "50ms transition_duration must be rejected as out of range, got: {:?}",
            errors.iter().map(ToString::to_string).collect::<Vec<_>>()
        );
    }

    #[test]
    fn validate_rejects_transition_duration_above_maximum() {
        // 11 s is above the 10 s ceiling — must be rejected with a
        // message that names the bound.
        let cfg = config_with_transition(Some("crossfade"), Some(Duration::from_secs(11)));
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        assert!(
            errors.iter().any(|e| {
                e.what == crate::error::E_SCREENSAVER_SOURCE
                    && e.detail.contains("transition_duration")
                    && e.detail.contains("out of range")
                    && e.detail.contains("100ms")
                    && e.detail.contains("10s")
            }),
            "11s transition_duration must be rejected as out of range, got: {:?}",
            errors.iter().map(ToString::to_string).collect::<Vec<_>>()
        );
    }

    #[test]
    fn validate_accepts_absent_transition_duration() {
        // Absent → None → render layer defaults to 1 s; validator
        // must accept it without flagging duration bounds.
        let cfg = config_with_transition(Some("crossfade"), None);
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        let err_msgs: Vec<String> = errors.iter().map(ToString::to_string).collect();
        assert!(
            !err_msgs.iter().any(|m| m.contains("transition_duration")),
            "absent transition_duration must be accepted (renders as 1s default), \
             got: {err_msgs:?}"
        );
    }

    // ── unknown-key tree includes transition / transition_duration ──────

    #[test]
    fn collect_unknown_keys_accepts_transition_in_screensaver() {
        let toml_str = r#"
config_version = 1

[displays.d1]
controllers = ["kwin-dpms"]
blank_mode = "power_off"

[displays.d1.screensaver]
trigger = "vacancy"
transition = "crossfade"
transition_duration = "500ms"
[[displays.d1.screensaver.source]]
path = "/tmp/img.png"
"#;
        let value: toml::Value = toml::from_str(toml_str).unwrap();
        let unknown = collect_unknown_keys(&value);
        assert!(
            unknown.is_empty(),
            "transition + transition_duration must be known keys under \
             displays..screensaver, got unknown: {:?}",
            unknown.iter().map(|u| &u.key_path).collect::<Vec<_>>()
        );
    }

    #[test]
    fn collect_unknown_keys_flags_typo_in_screensaver_transition() {
        let toml_str = r#"
config_version = 1

[displays.d1]
controllers = ["kwin-dpms"]
blank_mode = "power_off"

[displays.d1.screensaver]
trigger = "vacancy"
transish = "crossfade"
[[displays.d1.screensaver.source]]
path = "/tmp/img.png"
"#;
        let value: toml::Value = toml::from_str(toml_str).unwrap();
        let unknown = collect_unknown_keys(&value);
        assert!(
            unknown.iter().any(|u| u.key_path.contains("transish")),
            "expected transish to be flagged under the screensaver path, got {:?}",
            unknown.iter().map(|u| &u.key_path).collect::<Vec<_>>()
        );
    }

    #[test]
    fn top_level_unknown_key_rejected() {
        let toml_str = r"
config_version = 1
typo_top = true
";
        let value: toml::Value = toml::from_str(toml_str).unwrap();
        let unknown = collect_unknown_keys(&value);
        assert_ne!(unknown, Vec::<UnknownKey>::new());
        assert!(
            unknown.iter().any(|u| u.key_path == "typo_top"),
            "expected typo_top to be flagged, got {:?}",
            unknown
        );
    }

    #[test]
    fn passthrough_data_subkeys_not_flagged() {
        let toml_str = r#"
config_version = 1

[displays.tv]
controllers = ["ha-passthrough"]
blank_mode = "power_off"
ha_url = "http://ha.local"
blank_service = "switch.turn_off"
wake_service = "switch.turn_on"
modes = ["power_off"]

[displays.tv.wake_data]
entity_id = "switch.tv_power"
brightness = 255
"#;
        let value: toml::Value = toml::from_str(toml_str).unwrap();
        let unknown = collect_unknown_keys(&value);
        assert!(
            unknown.is_empty(),
            "expected no unknown keys for passthrough data, got {:?}",
            unknown
        );
    }

    #[test]
    fn hold_time_humantime_parse() {
        let toml_str = r#"
config_version = 1

[sensors.radar]
type = "usb-ld2410"
port = "/dev/ttyUSB0"
hold_time = "5s"

[sensors.desk]
type = "mqtt"
broker_url = "tcp://mqtt.local:1883"
topic = "sensors/desk"
stale_timeout = "5m"
"#;
        let cfg: Config = toml::from_str(toml_str).unwrap();
        let crate::config::schema::SensorConfig::UsbLd2410(radar) = &cfg.sensors["radar"] else {
            panic!("expected UsbLd2410")
        };
        assert_eq!(radar.hold_time, Some(std::time::Duration::from_secs(5)));

        let crate::config::schema::SensorConfig::Mqtt(desk) = &cfg.sensors["desk"] else {
            panic!("expected Mqtt")
        };
        assert_eq!(
            desk.stale_timeout,
            Some(std::time::Duration::from_secs(300))
        );
    }

    #[test]
    fn hold_time_must_not_exceed_effective_stale_timeout() {
        let errors = validate_str(
            r#"
config_version = 1

[sensors.radar]
type = "usb-ld2410"
port = "/dev/ttyUSB0"
kind = "motion"
hold_time = "6m"
"#,
        );
        assert!(errors.iter().any(|error| {
            error.detail.contains("hold_time")
                && error.detail.contains("effective stale_timeout")
                && error
                    .detail
                    .contains("lower hold_time or raise stale_timeout")
        }));
    }

    #[test]
    fn hold_time_at_or_below_stale_timeout_is_valid() {
        let errors = validate_str(
            r#"
config_version = 1

[daemon]
stale_sensor_timeout = "5m"

[sensors.radar]
type = "usb-ld2410"
port = "/dev/ttyUSB0"
kind = "motion"
hold_time = "5m"
"#,
        );
        assert!(
            !errors
                .iter()
                .any(|error| error.detail.contains("hold_time")),
            "unexpected hold/stale validation error: {errors:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn credentials_mode_0700_rejected() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join("dormant-test-creds-0700");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("creds.toml");
        std::fs::write(&path, "").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();

        let result = crate::config::load_credentials(&path);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("unsafe permissions")
        );
    }

    #[cfg(unix)]
    #[test]
    fn credentials_parses_mqtt_section() {
        // TOML inline table syntax for [mqtt."<url>"] sections.
        let dir = std::env::temp_dir().join("dormant-test-creds-mqtt");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("creds.toml");
        let toml_content = r#"
[mqtt."mqtt://192.0.2.5:1883"]
username = "icetea"
password = "test-pass"
"#;
        std::fs::write(&path, toml_content).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }

        let creds = crate::config::load_credentials(&path).unwrap();
        let mqtt_cred = creds
            .mqtt
            .get("mqtt://192.0.2.5:1883")
            .expect("mqtt creds not found");
        assert_eq!(mqtt_cred.username, "icetea");
        assert_eq!(mqtt_cred.password, "test-pass");
    }

    #[test]
    fn credentials_no_mqtt_section_parses_empty_map() {
        // Back-compat: existing creds files without [mqtt] parse fine.
        let dir = std::env::temp_dir().join("dormant-test-creds-no-mqtt");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("creds.toml");
        std::fs::write(&path, "ha_token = \"abc\"\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }

        let creds = crate::config::load_credentials(&path).unwrap();
        assert_eq!(creds.ha_token.as_deref(), Some("abc"));
        assert!(
            creds.mqtt.is_empty(),
            "mqtt map should be empty when absent"
        );
    }

    #[cfg(unix)]
    #[test]
    fn credentials_mode_0400_rejected() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join("dormant-test-creds-0400");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("creds.toml");
        std::fs::write(&path, "").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();

        let result = crate::config::load_credentials(&path);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("unsafe permissions")
        );
    }

    #[test]
    fn capability_union_kwin_dpms_ddcci_power_off_passes() {
        // kwin-dpms has NO modes, ddcci has PowerOff.
        // Per-controller check would fail on kwin-dpms; union must succeed.
        use crate::config::defaults;
        let caps: HashMap<String, Vec<BlankMode>> = HashMap::from([
            ("kwin-dpms".into(), vec![]),
            ("ddcci".into(), vec![BlankMode::PowerOff]),
        ]);
        let cfg = Config {
            config_version: 1,
            daemon: DaemonConfig::default(),
            sensors: IndexMap::new(),
            zones: IndexMap::new(),
            displays: IndexMap::from([(
                "main".into(),
                DisplayConfig {
                    output_panel: None,
                    controllers: vec!["kwin-dpms".into(), "ddcci".into()],
                    scope: crate::config::DisplayScope::Private,
                    shared_input_code: None,
                    shared_input_write_code: None,
                    shared_peer_input_code: None,
                    input_lock: None,
                    input_lock_topic: None,
                    shared_peer_input_write_code: None,
                    hooks: crate::config::HookSlots::default(),
                    blank_mode: Some(BlankMode::PowerOff),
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
                    command_timeout: crate::config::defaults::COMMAND_TIMEOUT,
                    restore_brightness: 80,
                    samsung_restore_backlight: defaults::SAMSUNG_RESTORE_BACKLIGHT,
                    treat_unreachable_as_blanked: true,
                    panel_type: crate::wear::PanelType::default(),
                    power_off_opt_in: false,
                    compositor_output: None,
                    sampling: None,
                },
            )]),
            rules: IndexMap::new(),
            wear: crate::config::schema::WearConfig::default(),
            notifications: crate::config::schema::NotificationsConfig::default(),
            watchdog: crate::config::schema::WatchdogConfig::default(),
            audio: crate::config::schema::AudioConfig::default(),
            coordination: crate::config::schema::CoordinationConfig::default(),
            keymap: crate::config::KeymapConfig::default(),
            input_filter: crate::config::InputFilterConfig::default(),
            publish: crate::config::PublishConfig::default(),
        };
        let creds = Credentials::default();
        let errors = validate(&cfg, &caps, &creds);
        assert!(
            !errors.iter().any(|e| e.what == "unsupported blank mode"),
            "expected no unsupported blank mode errors for union, got {:?}",
            errors
        );
    }

    #[test]
    fn empty_modes_display_fails_validation() {
        // Should 5 — `modes = []` on a `command` controller yields an empty
        // union; validate_display must produce a "blank-incapable display"
        // ValidationError (the operator-facing symptom) alongside the
        // per-controller "missing or empty 'modes'" check.
        use crate::config::defaults;
        let caps = test_capabilities();
        let creds = test_creds();
        let cfg = Config {
            config_version: 1,
            daemon: DaemonConfig::default(),
            sensors: IndexMap::new(),
            zones: IndexMap::new(),
            displays: IndexMap::from([(
                "blankless".into(),
                DisplayConfig {
                    output_panel: None,
                    controllers: vec!["command".into()],
                    scope: crate::config::DisplayScope::Private,
                    shared_input_code: None,
                    shared_input_write_code: None,
                    shared_peer_input_code: None,
                    input_lock: None,
                    input_lock_topic: None,
                    shared_peer_input_write_code: None,
                    hooks: crate::config::HookSlots::default(),
                    blank_mode: Some(BlankMode::PowerOff),
                    degraded_mode: None,
                    ladder: vec![],
                    screensaver: None,
                    output: None,
                    ddc_display: None,
                    host: None,
                    wol_mac: None,
                    blank_command: Some("true".into()),
                    wake_command: Some("true".into()),
                    // The empty-list case — the fix's primary target.
                    modes: Some(vec![]),
                    ha_url: None,
                    blank_service: None,
                    blank_data: None,
                    wake_service: None,
                    wake_data: None,
                    command_timeout: crate::config::defaults::COMMAND_TIMEOUT,
                    restore_brightness: 80,
                    samsung_restore_backlight: defaults::SAMSUNG_RESTORE_BACKLIGHT,
                    treat_unreachable_as_blanked: true,
                    panel_type: crate::wear::PanelType::default(),
                    power_off_opt_in: false,
                    compositor_output: None,
                    sampling: None,
                },
            )]),
            rules: IndexMap::new(),
            wear: crate::config::schema::WearConfig::default(),
            notifications: crate::config::schema::NotificationsConfig::default(),
            watchdog: crate::config::schema::WatchdogConfig::default(),
            audio: crate::config::schema::AudioConfig::default(),
            coordination: crate::config::schema::CoordinationConfig::default(),
            keymap: crate::config::KeymapConfig::default(),
            input_filter: crate::config::InputFilterConfig::default(),
            publish: crate::config::PublishConfig::default(),
        };

        let errors = validate(&cfg, &caps, &creds);
        assert!(
            errors.iter().any(|e| e.what == "blank-incapable display"),
            "expected 'blank-incapable display' error, got: {:?}",
            errors.iter().map(ToString::to_string).collect::<Vec<_>>()
        );
        assert!(
            errors
                .iter()
                .any(|e| e.what == "missing field" && e.detail.contains("modes")),
            "expected per-controller missing/empty modes error, got: {:?}",
            errors.iter().map(ToString::to_string).collect::<Vec<_>>()
        );
        // No "unsupported blank mode" error — the new branch short-circuits
        // that path when the union is empty (a duplicate root-cause noise).
        assert!(
            !errors.iter().any(|e| e.what == "unsupported blank mode"),
            "should not also flag blank_mode when the root cause is an empty union: {:?}",
            errors.iter().map(ToString::to_string).collect::<Vec<_>>()
        );
    }

    // ── Web-UI config keys ──────────────────────────────────────────────────

    #[test]
    fn web_keys_known_in_strict_mode() {
        let dir = std::env::temp_dir().join("dormant-test-web-keys-known");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("web_keys.toml");
        std::fs::write(
            &path,
            "config_version = 1\n[daemon]\nweb_port = 8080\nweb_bind = \"127.0.0.1\"\nweb_allow_nonloopback = false\n",
        )
        .unwrap();
        assert!(
            crate::config::load_config(&path, Strictness::Strict).is_ok(),
            "web_* keys must be in KNOWN_KEYS"
        );
    }

    #[test]
    fn nonloopback_bind_rejected_without_override() {
        let dir = std::env::temp_dir().join("dormant-test-nonloopback-reject");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("nonloopback.toml");
        std::fs::write(
            &path,
            "config_version = 1\n[daemon]\nweb_port = 8080\nweb_bind = \"0.0.0.0\"\n",
        )
        .unwrap();
        let result = crate::config::load_config(&path, Strictness::Strict);
        // The non-loopback check runs in validate(), not in load_config(),
        // so the parse succeeds — the test verifies the validate gate.
        // In practice, App::build runs validate() which catches this.
        let (cfg, _) = result.unwrap();
        let errors = super::validate(
            &cfg,
            &std::collections::HashMap::new(),
            &Credentials::default(),
        );
        let joined = errors
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            joined.contains("web_allow_nonloopback"),
            "expected error mentioning web_allow_nonloopback, got: {joined}"
        );
    }

    #[test]
    fn nonloopback_bind_allowed_with_override() {
        let dir = std::env::temp_dir().join("dormant-test-nonloopback-allow");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("nonloopback_allow.toml");
        std::fs::write(
            &path,
            "config_version = 1\n[daemon]\nweb_port = 8080\nweb_bind = \"0.0.0.0\"\nweb_allow_nonloopback = true\n",
        )
        .unwrap();
        let (cfg, _) = crate::config::load_config(&path, Strictness::Strict).unwrap();
        let errors = super::validate(
            &cfg,
            &std::collections::HashMap::new(),
            &Credentials::default(),
        );
        assert_eq!(errors, Vec::<ValidationError>::new());
    }

    // ── Helpers ────────────────────────────────────────────────────────────

    fn valid_full_config() -> Config {
        let toml_str = include_str!("../../tests/fixtures/config/valid_full.toml");
        toml::from_str(toml_str).unwrap()
    }

    // ── R2 ladder desugar tests ────────────────────────────────────────────

    #[test]
    fn ladder_desugar_blank_mode_power_off() {
        use crate::config::defaults;
        let dc = DisplayConfig {
            output_panel: None,
            blank_mode: Some(BlankMode::PowerOff),
            scope: crate::config::DisplayScope::Private,
            shared_input_code: None,
            shared_input_write_code: None,
            shared_peer_input_code: None,
            input_lock: None,
            input_lock_topic: None,
            shared_peer_input_write_code: None,
            hooks: crate::config::HookSlots::default(),
            degraded_mode: None,
            ladder: vec![],
            screensaver: None,
            controllers: vec!["ddcci".into()],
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
            command_timeout: crate::config::defaults::COMMAND_TIMEOUT,
            restore_brightness: 80,
            samsung_restore_backlight: defaults::SAMSUNG_RESTORE_BACKLIGHT,
            treat_unreachable_as_blanked: true,
            panel_type: crate::wear::PanelType::default(),
            power_off_opt_in: false,
            compositor_output: None,
            sampling: None,
        };
        let ladder = dc.normalized_ladder();
        assert_eq!(ladder.len(), 1);
        assert_eq!(ladder[0].kind, StageKind::Controller(BlankMode::PowerOff));
        assert_eq!(ladder[0].dwell, None);
    }

    #[test]
    fn ladder_desugar_blank_mode_screen_off_audio_on() {
        let dc = DisplayConfig {
            blank_mode: Some(BlankMode::ScreenOffAudioOn),
            ..blank_display_config()
        };
        let ladder = dc.normalized_ladder();
        assert_eq!(ladder.len(), 1);
        assert_eq!(
            ladder[0].kind,
            StageKind::Controller(BlankMode::ScreenOffAudioOn)
        );
    }

    #[test]
    fn ladder_desugar_blank_mode_brightness_zero() {
        let dc = DisplayConfig {
            blank_mode: Some(BlankMode::BrightnessZero),
            ..blank_display_config()
        };
        let ladder = dc.normalized_ladder();
        assert_eq!(ladder.len(), 1);
        assert_eq!(
            ladder[0].kind,
            StageKind::Controller(BlankMode::BrightnessZero)
        );
    }

    #[test]
    fn samsung_restore_backlight_in_range_accepted() {
        let mut dc = blank_display_config();
        dc.samsung_restore_backlight = 50;
        let cfg = Config {
            config_version: 1,
            daemon: DaemonConfig::default(),
            sensors: IndexMap::new(),
            zones: IndexMap::new(),
            displays: IndexMap::from([("d".into(), dc)]),
            rules: IndexMap::new(),
            wear: crate::config::schema::WearConfig::default(),
            notifications: crate::config::schema::NotificationsConfig::default(),
            watchdog: crate::config::schema::WatchdogConfig::default(),
            audio: crate::config::schema::AudioConfig::default(),
            coordination: crate::config::schema::CoordinationConfig::default(),
            keymap: crate::config::KeymapConfig::default(),
            input_filter: crate::config::InputFilterConfig::default(),
            publish: crate::config::PublishConfig::default(),
        };
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        assert!(
            errors
                .iter()
                .all(|e| e.what != "invalid samsung_restore_backlight"),
            "in-range samsung_restore_backlight=50 should not error: {errors:?}"
        );
    }

    #[test]
    fn samsung_restore_backlight_out_of_range_rejected() {
        let mut dc = blank_display_config();
        dc.samsung_restore_backlight = 51;
        let cfg = Config {
            config_version: 1,
            daemon: DaemonConfig::default(),
            sensors: IndexMap::new(),
            zones: IndexMap::new(),
            displays: IndexMap::from([("d".into(), dc)]),
            rules: IndexMap::new(),
            wear: crate::config::schema::WearConfig::default(),
            notifications: crate::config::schema::NotificationsConfig::default(),
            watchdog: crate::config::schema::WatchdogConfig::default(),
            audio: crate::config::schema::AudioConfig::default(),
            coordination: crate::config::schema::CoordinationConfig::default(),
            keymap: crate::config::KeymapConfig::default(),
            input_filter: crate::config::InputFilterConfig::default(),
            publish: crate::config::PublishConfig::default(),
        };
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        assert!(
            errors
                .iter()
                .any(|e| e.what == "invalid samsung_restore_backlight"),
            "out-of-range samsung_restore_backlight=51 must error"
        );
        let detail = errors
            .iter()
            .find(|e| e.what == "invalid samsung_restore_backlight")
            .map(|e| e.detail.clone())
            .unwrap_or_default();
        assert!(
            detail.contains("1..=50"),
            "error detail should describe the 1..=50 scale: {detail}"
        );
    }

    #[test]
    fn samsung_restore_backlight_zero_rejected() {
        let mut dc = blank_display_config();
        dc.samsung_restore_backlight = 0;
        let cfg = Config {
            config_version: 1,
            daemon: DaemonConfig::default(),
            sensors: IndexMap::new(),
            zones: IndexMap::new(),
            displays: IndexMap::from([("d".into(), dc)]),
            rules: IndexMap::new(),
            wear: crate::config::schema::WearConfig::default(),
            notifications: crate::config::schema::NotificationsConfig::default(),
            watchdog: crate::config::schema::WatchdogConfig::default(),
            audio: crate::config::schema::AudioConfig::default(),
            coordination: crate::config::schema::CoordinationConfig::default(),
            keymap: crate::config::KeymapConfig::default(),
            input_filter: crate::config::InputFilterConfig::default(),
            publish: crate::config::PublishConfig::default(),
        };
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        let samsung_errors: Vec<_> = errors
            .iter()
            .filter(|e| e.what == "invalid samsung_restore_backlight")
            .collect();
        assert_eq!(
            samsung_errors.len(),
            1,
            "exactly one error for samsung_restore_backlight=0, got: {errors:?}"
        );
        assert!(
            samsung_errors[0].detail.contains("dark panel"),
            "error must state the reason: {}",
            samsung_errors[0].detail
        );
    }

    #[test]
    fn samsung_restore_backlight_one_accepted() {
        let mut dc = blank_display_config();
        dc.samsung_restore_backlight = 1;
        let cfg = Config {
            config_version: 1,
            daemon: DaemonConfig::default(),
            sensors: IndexMap::new(),
            zones: IndexMap::new(),
            displays: IndexMap::from([("d".into(), dc)]),
            rules: IndexMap::new(),
            wear: crate::config::schema::WearConfig::default(),
            notifications: crate::config::schema::NotificationsConfig::default(),
            watchdog: crate::config::schema::WatchdogConfig::default(),
            audio: crate::config::schema::AudioConfig::default(),
            coordination: crate::config::schema::CoordinationConfig::default(),
            keymap: crate::config::KeymapConfig::default(),
            input_filter: crate::config::InputFilterConfig::default(),
            publish: crate::config::PublishConfig::default(),
        };
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        assert!(
            errors
                .iter()
                .all(|e| e.what != "invalid samsung_restore_backlight"),
            "in-range samsung_restore_backlight=1 should not error: {errors:?}"
        );
    }

    #[test]
    fn restore_brightness_zero_rejected() {
        let mut dc = blank_display_config();
        dc.restore_brightness = 0;
        let cfg = Config {
            config_version: 1,
            daemon: DaemonConfig::default(),
            sensors: IndexMap::new(),
            zones: IndexMap::new(),
            displays: IndexMap::from([("d".into(), dc)]),
            rules: IndexMap::new(),
            wear: crate::config::schema::WearConfig::default(),
            notifications: crate::config::schema::NotificationsConfig::default(),
            watchdog: crate::config::schema::WatchdogConfig::default(),
            audio: crate::config::schema::AudioConfig::default(),
            coordination: crate::config::schema::CoordinationConfig::default(),
            keymap: crate::config::KeymapConfig::default(),
            input_filter: crate::config::InputFilterConfig::default(),
            publish: crate::config::PublishConfig::default(),
        };
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        let restore_errors: Vec<_> = errors
            .iter()
            .filter(|e| e.what == "invalid restore_brightness")
            .collect();
        assert_eq!(
            restore_errors.len(),
            1,
            "exactly one error for restore_brightness=0, got: {errors:?}"
        );
        assert!(restore_errors[0].detail.contains("dark panel"));
    }

    #[test]
    fn restore_brightness_one_accepted() {
        let mut dc = blank_display_config();
        dc.restore_brightness = 1;
        let cfg = Config {
            config_version: 1,
            daemon: DaemonConfig::default(),
            sensors: IndexMap::new(),
            zones: IndexMap::new(),
            displays: IndexMap::from([("d".into(), dc)]),
            rules: IndexMap::new(),
            wear: crate::config::schema::WearConfig::default(),
            notifications: crate::config::schema::NotificationsConfig::default(),
            watchdog: crate::config::schema::WatchdogConfig::default(),
            audio: crate::config::schema::AudioConfig::default(),
            coordination: crate::config::schema::CoordinationConfig::default(),
            keymap: crate::config::KeymapConfig::default(),
            input_filter: crate::config::InputFilterConfig::default(),
            publish: crate::config::PublishConfig::default(),
        };
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        assert!(
            errors
                .iter()
                .all(|e| e.what != "invalid restore_brightness"),
            "in-range restore_brightness=1 should not error: {errors:?}"
        );
    }

    #[test]
    fn restore_brightness_100_accepted() {
        let mut dc = blank_display_config();
        dc.restore_brightness = 100;
        let cfg = Config {
            config_version: 1,
            daemon: DaemonConfig::default(),
            sensors: IndexMap::new(),
            zones: IndexMap::new(),
            displays: IndexMap::from([("d".into(), dc)]),
            rules: IndexMap::new(),
            wear: crate::config::schema::WearConfig::default(),
            notifications: crate::config::schema::NotificationsConfig::default(),
            watchdog: crate::config::schema::WatchdogConfig::default(),
            audio: crate::config::schema::AudioConfig::default(),
            coordination: crate::config::schema::CoordinationConfig::default(),
            keymap: crate::config::KeymapConfig::default(),
            input_filter: crate::config::InputFilterConfig::default(),
            publish: crate::config::PublishConfig::default(),
        };
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        assert!(
            errors
                .iter()
                .all(|e| e.what != "invalid restore_brightness"),
            "in-range restore_brightness=100 should not error: {errors:?}"
        );
    }

    #[test]
    fn both_blank_mode_and_ladder_rejected() {
        let dir = std::env::temp_dir().join("dormant-test-both-ladder");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("both.toml");
        std::fs::write(
            &path,
            r#"
config_version = 1
[displays.d]
controllers = ["ddcci"]
blank_mode = "power_off"
[[displays.d.ladder]]
kind = "power_off"
[[displays.d.ladder]]
kind = "render_black"
dwell = "5s"
"#,
        )
        .unwrap();
        let result = crate::config::load_config(&path, Strictness::Strict);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("exactly one"),
            "expected 'exactly one' error, got: {err}"
        );
    }

    #[test]
    fn neither_blank_mode_nor_ladder_rejected() {
        let dir = std::env::temp_dir().join("dormant-test-neither");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("neither.toml");
        std::fs::write(
            &path,
            r#"
config_version = 1
[displays.d]
controllers = ["ddcci"]
"#,
        )
        .unwrap();
        let result = crate::config::load_config(&path, Strictness::Strict);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("needs blank_mode or ladder"),
            "expected 'needs blank_mode or ladder' error, got: {err}"
        );
    }

    #[test]
    fn degraded_mode_with_ladder_rejected() {
        let dir = std::env::temp_dir().join("dormant-test-degraded-ladder");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("degraded.toml");
        std::fs::write(
            &path,
            r#"
config_version = 1
[displays.d]
controllers = ["ddcci"]
degraded_mode = "power_off"
[[displays.d.ladder]]
kind = "power_off"
"#,
        )
        .unwrap();
        let result = crate::config::load_config(&path, Strictness::Strict);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("degraded_mode alongside ladder"),
            "expected degraded+ladder error, got: {err}"
        );
    }

    #[cfg(feature = "render")]
    #[test]
    fn ladder_render_black_on_local_display_loads() {
        let dir = std::env::temp_dir().join("dormant-test-ladder-render-ok");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("render_ok.toml");
        std::fs::write(
            &path,
            r#"
config_version = 1
[sensors.s]
type = "mqtt"
broker_url = "tcp://mqtt.local:1883"
topic = "sensors/test"
[zones.z]
mode = "any"
members = ["s"]
[rules.r]
zone = "z"
displays = ["d"]
[displays.d]
controllers = ["ddcci"]
output = "DP-1"
[[displays.d.ladder]]
kind = "render_black"
dwell = "5s"
[[displays.d.ladder]]
kind = "power_off"
"#,
        )
        .unwrap();
        let result = crate::config::load_config(&path, Strictness::Strict);
        assert!(result.is_ok(), "expected OK, got {:?}", result.err());
        let (cfg, _) = result.unwrap();
        let caps = test_capabilities();
        let errors = validate(&cfg, &caps, &Credentials::default());
        assert!(
            errors.is_empty(),
            "expected no errors on ddcci with render feature, got: {:?}",
            errors.iter().map(ToString::to_string).collect::<Vec<_>>()
        );
    }

    #[cfg(not(feature = "render"))]
    #[test]
    fn ladder_render_black_without_feature_errors() {
        let dir = std::env::temp_dir().join("dormant-test-ladder-norender");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("norender.toml");
        std::fs::write(
            &path,
            r#"
config_version = 1
[displays.d]
controllers = ["ddcci"]
[[displays.d.ladder]]
kind = "render_black"
dwell = "5s"
[[displays.d.ladder]]
kind = "power_off"
"#,
        )
        .unwrap();
        let result = crate::config::load_config(&path, Strictness::Strict);
        assert!(result.is_ok(), "expected OK, got {:?}", result.err());
        let (cfg, _) = result.unwrap();
        let caps = test_capabilities();
        let errors = validate(&cfg, &caps, &Credentials::default());
        let errs: Vec<_> = errors.iter().map(ToString::to_string).collect();
        assert!(
            errs.iter().any(|e| {
                e.contains(crate::error::E_RENDER_UNAVAILABLE)
                    && e.contains("without the render feature")
            }),
            "expected E_RENDER_UNAVAILABLE render-feature error, got: {:?}",
            errs
        );
    }

    #[cfg(feature = "render")]
    #[test]
    fn ladder_render_on_remote_only_errors() {
        let dir = std::env::temp_dir().join("dormant-test-render-remote");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("remote.toml");
        std::fs::write(
            &path,
            r#"
config_version = 1
[displays.d]
controllers = ["samsung-tizen"]
host = "192.168.1.50"
[[displays.d.ladder]]
kind = "render_black"
dwell = "5s"
[[displays.d.ladder]]
kind = "screen_off_audio_on"
"#,
        )
        .unwrap();
        let (cfg, _) = crate::config::load_config(&path, Strictness::Strict).unwrap();
        let mut caps = test_capabilities();
        // Ensure samsung-tizen is in caps
        caps.entry("samsung-tizen".into())
            .or_insert_with(|| vec![BlankMode::ScreenOffAudioOn, BlankMode::PowerOff]);
        let creds = Credentials {
            ha_token: None,
            samsung: IndexMap::from([("192.168.1.50".into(), "test-token".into())]),
            mqtt: IndexMap::new(),
        };
        let errors = validate(&cfg, &caps, &creds);
        let errs: Vec<_> = errors.iter().map(ToString::to_string).collect();
        assert!(
            errs.iter().any(|e| {
                e.contains(crate::error::E_RENDER_UNAVAILABLE) && e.contains("remote")
            }),
            "expected E_RENDER_UNAVAILABLE remote error, got: {:?}",
            errs
        );
    }

    #[test]
    fn ladder_non_terminal_without_dwell_errors() {
        let dir = std::env::temp_dir().join("dormant-test-ladder-no-dwell");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("nodwell.toml");
        std::fs::write(
            &path,
            r#"
config_version = 1
[displays.d]
controllers = ["ddcci"]
[[displays.d.ladder]]
kind = "power_off"
[[displays.d.ladder]]
kind = "screen_off_audio_on"
"#,
        )
        .unwrap();
        let (cfg, _) = crate::config::load_config(&path, Strictness::Strict).unwrap();
        let caps = test_capabilities();
        let errors = validate(&cfg, &caps, &Credentials::default());
        let errs: Vec<_> = errors.iter().map(ToString::to_string).collect();
        assert!(
            errs.iter()
                .any(|e| e.contains("non-terminal") && e.contains("dwell")),
            "expected non-terminal-dwell error, got: {:?}",
            errs
        );
    }

    #[test]
    fn ladder_unknown_subkey_in_strict_mode_rejected() {
        let dir = std::env::temp_dir().join("dormant-test-ladder-unknown-key");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("unknown_subkey.toml");
        std::fs::write(
            &path,
            r#"
config_version = 1
[displays.d]
controllers = ["ddcci"]
[[displays.d.ladder]]
kind = "power_off"
bogus = true
"#,
        )
        .unwrap();
        let result = crate::config::load_config(&path, Strictness::Strict);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("bogus"),
            "expected unknown-key error mentioning bogus, got: {err}"
        );
    }

    #[test]
    fn screensaver_trigger_unsupported_rejected() {
        let dir = std::env::temp_dir().join("dormant-test-screensaver-trigger");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("trigger.toml");
        std::fs::write(
            &path,
            r#"
config_version = 1
[displays.d]
controllers = ["ddcci"]
output = "DP-1"
[[displays.d.ladder]]
kind = "render_screensaver"
[displays.d.screensaver]
trigger = "idle"
[[displays.d.screensaver.source]]
path = "/tmp/pics"
"#,
        )
        .unwrap();
        let (cfg, _) = crate::config::load_config(&path, Strictness::Strict).unwrap();
        let caps = test_capabilities();
        let errors = validate(&cfg, &caps, &Credentials::default());
        let errs: Vec<_> = errors.iter().map(ToString::to_string).collect();
        assert!(
            errs.iter().any(|e| {
                e.contains(crate::error::E_SCREENSAVER_SOURCE)
                    && e.contains("vacancy")
                    && e.contains("idle")
            }),
            "expected E_SCREENSAVER_SOURCE trigger error for 'idle', got: {:?}",
            errs
        );
    }

    #[cfg(feature = "render")]
    #[test]
    fn screensaver_empty_source_errors() {
        let dir = std::env::temp_dir().join("dormant-test-ss-empty-source");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("empty_source.toml");
        std::fs::write(
            &path,
            r#"
config_version = 1
[displays.d]
controllers = ["ddcci"]
output = "DP-1"
[[displays.d.ladder]]
kind = "render_screensaver"
[displays.d.screensaver]
"#,
        )
        .unwrap();
        let (cfg, _) = crate::config::load_config(&path, Strictness::Strict).unwrap();
        let errors = validate(&cfg, &test_capabilities(), &Credentials::default());
        let errs: Vec<_> = errors.iter().map(ToString::to_string).collect();
        assert!(
            errs.iter()
                .any(|e| e.contains(crate::error::E_SCREENSAVER_SOURCE)),
            "expected E_SCREENSAVER_SOURCE for empty source, got: {:?}",
            errs
        );
    }

    #[cfg(feature = "render")]
    #[test]
    fn screensaver_path_and_urls_conflict_errors() {
        let dir = std::env::temp_dir().join("dormant-test-ss-path-urls");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("conflict.toml");
        std::fs::write(
            &path,
            r#"
config_version = 1
[displays.d]
controllers = ["ddcci"]
output = "DP-1"
[[displays.d.ladder]]
kind = "render_screensaver"
[displays.d.screensaver]
[[displays.d.screensaver.source]]
path = "/tmp/pics"
urls = ["https://example.com/img.jpg"]
"#,
        )
        .unwrap();
        let (cfg, _) = crate::config::load_config(&path, Strictness::Strict).unwrap();
        let errors = validate(&cfg, &test_capabilities(), &Credentials::default());
        let errs: Vec<_> = errors.iter().map(ToString::to_string).collect();
        assert!(
            errs.iter().any(|e| {
                e.contains(crate::error::E_SCREENSAVER_SOURCE) && e.contains("pick exactly one")
            }),
            "expected E_SCREENSAVER_SOURCE path-urls conflict error, got: {:?}",
            errs
        );
    }

    #[cfg(feature = "render")]
    #[test]
    fn screensaver_empty_source_neither_path_nor_urls_errors() {
        let dir = std::env::temp_dir().join("dormant-test-ss-neither");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("neither.toml");
        std::fs::write(
            &path,
            r#"
config_version = 1
[displays.d]
controllers = ["ddcci"]
output = "DP-1"
[[displays.d.ladder]]
kind = "render_screensaver"
[displays.d.screensaver]
[[displays.d.screensaver.source]]
path = "/tmp/pics"
[[displays.d.screensaver.source]]
shuffle = true
"#,
        )
        .unwrap();
        let (cfg, _) = crate::config::load_config(&path, Strictness::Strict).unwrap();
        let errors = validate(&cfg, &test_capabilities(), &Credentials::default());
        let errs: Vec<_> = errors.iter().map(ToString::to_string).collect();
        assert!(
            errs.iter().any(|e| {
                e.contains(crate::error::E_SCREENSAVER_SOURCE) && e.contains("neither")
            }),
            "expected E_SCREENSAVER_SOURCE neither-path-nor-urls error, got: {:?}",
            errs
        );
    }

    #[cfg(feature = "render")]
    #[test]
    fn screensaver_shuffle_order_conflict_errors() {
        let dir = std::env::temp_dir().join("dormant-test-ss-shuffle-order");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("shuffle_order.toml");
        std::fs::write(
            &path,
            r#"
config_version = 1
[displays.d]
controllers = ["ddcci"]
output = "DP-1"
[[displays.d.ladder]]
kind = "render_screensaver"
[displays.d.screensaver]
[[displays.d.screensaver.source]]
path = "/tmp/pics"
shuffle = true
order = "sequential"
"#,
        )
        .unwrap();
        let (cfg, _) = crate::config::load_config(&path, Strictness::Strict).unwrap();
        let errors = validate(&cfg, &test_capabilities(), &Credentials::default());
        let errs: Vec<_> = errors.iter().map(ToString::to_string).collect();
        assert!(
            errs.iter().any(|e| {
                e.contains(crate::error::E_SCREENSAVER_SOURCE) && e.contains("pick exactly one")
            }),
            "expected E_SCREENSAVER_SOURCE shuffle-order conflict error, got: {:?}",
            errs
        );
    }

    #[cfg(feature = "render")]
    #[test]
    fn screensaver_wear_even_order_is_accepted() {
        let value: toml::Value = toml::from_str(
            r#"
config_version = 1
[displays.d]
controllers = ["ddcci"]
output = "DP-1"
[[displays.d.ladder]]
kind = "render_screensaver"
[displays.d.screensaver]
[[displays.d.screensaver.source]]
path = "/tmp/pics"
order = "wear-even"
wear_tag = "bright"
"#,
        )
        .unwrap();
        let cfg: Config = value.try_into().unwrap();
        let errors = validate(&cfg, &test_capabilities(), &Credentials::default());
        assert!(
            !errors
                .iter()
                .any(|e| e.what == crate::error::E_SCREENSAVER_SOURCE),
            "{errors:?}"
        );
    }

    #[cfg(feature = "render")]
    #[test]
    fn screensaver_unknown_wear_tag_is_rejected() {
        let value: toml::Value = toml::from_str(
            r#"
config_version = 1
[displays.d]
controllers = ["ddcci"]
output = "DP-1"
[[displays.d.ladder]]
kind = "render_screensaver"
[displays.d.screensaver]
[[displays.d.screensaver.source]]
path = "/tmp/pics"
wear_tag = "white"
"#,
        )
        .unwrap();
        let cfg: Config = value.try_into().unwrap();
        let errors = validate(&cfg, &test_capabilities(), &Credentials::default());
        assert!(errors.iter().any(|error| {
            error
                .to_string()
                .contains(crate::error::E_SCREENSAVER_SOURCE)
                && error.to_string().contains("white")
        }));
    }

    #[cfg(feature = "render")]
    #[test]
    fn screensaver_wear_knobs_accept_unit_interval_endpoints() {
        let value: toml::Value = toml::from_str(
            r#"
config_version = 1
[displays.d]
controllers = ["ddcci"]
output = "DP-1"
[[displays.d.ladder]]
kind = "render_screensaver"
[displays.d.screensaver]
wear_temperature = 0.0
shift_heat_bias = 1.0
[[displays.d.screensaver.source]]
path = "/tmp/pics"
"#,
        )
        .unwrap();
        let cfg: Config = value.try_into().unwrap();
        let errors = validate(&cfg, &test_capabilities(), &Credentials::default());
        assert!(
            !errors
                .iter()
                .any(|e| e.what == crate::error::E_SCREENSAVER_SOURCE),
            "{errors:?}"
        );
    }

    #[cfg(feature = "render")]
    #[test]
    fn screensaver_wear_knobs_reject_non_finite_and_out_of_range() {
        let value: toml::Value = toml::from_str(
            r#"
config_version = 1
[displays.d]
controllers = ["ddcci"]
output = "DP-1"
[[displays.d.ladder]]
kind = "render_screensaver"
[displays.d.screensaver]
[[displays.d.screensaver.source]]
path = "/tmp/pics"
"#,
        )
        .unwrap();
        let mut cfg: Config = value.try_into().unwrap();
        for (temperature, bias, field) in [
            (f64::NAN, 0.5, "wear_temperature"),
            (-0.1, 0.5, "wear_temperature"),
            (0.5, 1.1, "shift_heat_bias"),
        ] {
            {
                let screensaver = cfg
                    .displays
                    .get_mut("d")
                    .unwrap()
                    .screensaver
                    .as_mut()
                    .unwrap();
                screensaver.wear_temperature = temperature;
                screensaver.shift_heat_bias = bias;
            }
            let errors = validate(&cfg, &test_capabilities(), &Credentials::default());
            assert!(
                errors.iter().any(|error| {
                    error.what == crate::error::E_SCREENSAVER_SOURCE
                        && error.detail.contains(field)
                        && error.detail.contains("0.0..=1.0")
                }),
                "expected {field} range error, got {errors:?}"
            );
        }
    }

    #[cfg(feature = "render")]
    #[test]
    fn screensaver_wear_keys_are_known_in_strict_mode() {
        let value: toml::Value = toml::from_str(
            r#"
config_version = 1
[displays.d]
controllers = ["ddcci"]
[displays.d.screensaver]
wear_temperature = 0.05
shift_heat_bias = 0.25
[[displays.d.screensaver.source]]
path = "/tmp/pics"
order = "wear-even"
wear_tag = "dark"
"#,
        )
        .unwrap();
        assert!(
            collect_unknown_keys(&value).is_empty(),
            "{:?}",
            collect_unknown_keys(&value)
        );
    }

    #[cfg(feature = "render")]
    #[test]
    fn screensaver_unknown_order_errors() {
        let dir = std::env::temp_dir().join("dormant-test-ss-unknown-order");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("unknown_order.toml");
        std::fs::write(
            &path,
            r#"
config_version = 1
[displays.d]
controllers = ["ddcci"]
output = "DP-1"
[[displays.d.ladder]]
kind = "render_screensaver"
[displays.d.screensaver]
[[displays.d.screensaver.source]]
path = "/tmp/pics"
order = "random"
"#,
        )
        .unwrap();
        let (cfg, _) = crate::config::load_config(&path, Strictness::Strict).unwrap();
        let errors = validate(&cfg, &test_capabilities(), &Credentials::default());
        let errs: Vec<_> = errors.iter().map(ToString::to_string).collect();
        assert!(
            errs.iter().any(|e| {
                e.contains(crate::error::E_SCREENSAVER_SOURCE) && e.contains("random")
            }),
            "expected E_SCREENSAVER_SOURCE unknown-order error, got: {:?}",
            errs
        );
    }

    #[cfg(feature = "render")]
    #[test]
    fn screensaver_image_duration_zero_errors() {
        let dir = std::env::temp_dir().join("dormant-test-ss-imgdur-zero");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("zero_duration.toml");
        std::fs::write(
            &path,
            r#"
config_version = 1
[displays.d]
controllers = ["ddcci"]
output = "DP-1"
[[displays.d.ladder]]
kind = "render_screensaver"
[displays.d.screensaver]
[[displays.d.screensaver.source]]
path = "/tmp/pics"
image_duration = "0s"
"#,
        )
        .unwrap();
        let (cfg, _) = crate::config::load_config(&path, Strictness::Strict).unwrap();
        let errors = validate(&cfg, &test_capabilities(), &Credentials::default());
        let errs: Vec<_> = errors.iter().map(ToString::to_string).collect();
        assert!(
            errs.iter()
                .any(|e| e.contains("invalid duration") && e.contains("image_duration")),
            "expected invalid-duration error for image_duration=0, got: {:?}",
            errs
        );
    }

    #[cfg(feature = "render")]
    #[test]
    fn screensaver_valid_config_passes() {
        let dir = std::env::temp_dir().join("dormant-test-ss-valid");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("valid_ss.toml");
        std::fs::write(
            &path,
            r#"
config_version = 1
[sensors.s]
type = "mqtt"
broker_url = "tcp://mqtt.local:1883"
topic = "sensors/test"
[zones.z]
mode = "any"
members = ["s"]
[rules.r]
zone = "z"
displays = ["d"]
[displays.d]
controllers = ["ddcci"]
output = "DP-1"
[[displays.d.ladder]]
kind = "render_screensaver"
[displays.d.screensaver]
trigger = "vacancy"
audio = true
[[displays.d.screensaver.source]]
path = "/tmp/pics"
shuffle = true
image_duration = "3s"
[[displays.d.screensaver.source]]
urls = ["https://example.com/img.jpg"]
order = "sequential"
"#,
        )
        .unwrap();
        let (cfg, _) = crate::config::load_config(&path, Strictness::Strict).unwrap();
        let errors = validate(&cfg, &test_capabilities(), &Credentials::default());
        let errs: Vec<_> = errors.iter().map(ToString::to_string).collect();
        assert!(
            errors.is_empty(),
            "expected no errors on valid screensaver config, got: {:?}",
            errs
        );
    }

    #[cfg(feature = "render")]
    #[test]
    fn render_stage_without_output_errors() {
        let dir = std::env::temp_dir().join("dormant-test-render-no-out");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("no_output.toml");
        std::fs::write(
            &path,
            r#"
config_version = 1
[displays.d]
controllers = ["ddcci"]
[[displays.d.ladder]]
kind = "render_black"
dwell = "5s"
[[displays.d.ladder]]
kind = "power_off"
"#,
        )
        .unwrap();
        let (cfg, _) = crate::config::load_config(&path, Strictness::Strict).unwrap();
        let errors = validate(&cfg, &test_capabilities(), &Credentials::default());
        let errs: Vec<_> = errors.iter().map(ToString::to_string).collect();
        assert!(
            errs.iter().any(|e| {
                e.contains(crate::error::E_CONFIG_INVALID)
                    && e.contains('d')
                    && e.contains("output")
            }),
            "expected E_CONFIG_INVALID output-missing error, got: {:?}",
            errs
        );
    }

    #[cfg(feature = "render")]
    #[test]
    fn render_stage_with_output_validates_ok() {
        let dir = std::env::temp_dir().join("dormant-test-render-with-out");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("with_output.toml");
        std::fs::write(
            &path,
            r#"
config_version = 1
[sensors.s]
type = "mqtt"
broker_url = "tcp://mqtt.local:1883"
topic = "sensors/test"
[zones.z]
mode = "any"
members = ["s"]
[rules.r]
zone = "z"
displays = ["d"]
[displays.d]
controllers = ["ddcci"]
output = "DP-1"
[[displays.d.ladder]]
kind = "render_black"
dwell = "5s"
[[displays.d.ladder]]
kind = "power_off"
"#,
        )
        .unwrap();
        let (cfg, _) = crate::config::load_config(&path, Strictness::Strict).unwrap();
        let errors = validate(&cfg, &test_capabilities(), &Credentials::default());
        assert!(
            errors.is_empty(),
            "expected no errors on render black with output, got: {:?}",
            errors.iter().map(ToString::to_string).collect::<Vec<_>>()
        );
    }

    #[test]
    fn controller_only_ladder_without_output_ok() {
        let dir = std::env::temp_dir().join("dormant-test-ctl-no-out");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ctl_no_out.toml");
        std::fs::write(
            &path,
            r#"
config_version = 1
[sensors.s]
type = "mqtt"
broker_url = "tcp://mqtt.local:1883"
topic = "sensors/test"
[zones.z]
mode = "any"
members = ["s"]
[rules.r]
zone = "z"
displays = ["d"]
[displays.d]
controllers = ["ddcci"]
[[displays.d.ladder]]
kind = "power_off"
"#,
        )
        .unwrap();
        let (cfg, _) = crate::config::load_config(&path, Strictness::Strict).unwrap();
        let errors = validate(&cfg, &test_capabilities(), &Credentials::default());
        assert!(
            errors.is_empty(),
            "expected no errors on controller-only ladder without output, got: {:?}",
            errors.iter().map(ToString::to_string).collect::<Vec<_>>()
        );
    }

    /// Minimal `DisplayConfig` with all defaults filled in, for use in
    /// desugar tests where only `blank_mode` varies.
    fn blank_display_config() -> DisplayConfig {
        use crate::config::defaults;
        DisplayConfig {
            output_panel: None,
            blank_mode: None,
            scope: crate::config::DisplayScope::Private,
            shared_input_code: None,
            shared_input_write_code: None,
            shared_peer_input_code: None,
            input_lock: None,
            input_lock_topic: None,
            shared_peer_input_write_code: None,
            hooks: crate::config::HookSlots::default(),
            degraded_mode: None,
            ladder: vec![],
            screensaver: None,
            controllers: vec!["ddcci".into()],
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
            command_timeout: defaults::COMMAND_TIMEOUT,
            restore_brightness: 80,
            samsung_restore_backlight: defaults::SAMSUNG_RESTORE_BACKLIGHT,
            treat_unreachable_as_blanked: true,
            panel_type: crate::wear::PanelType::default(),
            power_off_opt_in: false,
            compositor_output: None,
            sampling: None,
        }
    }

    // ── is_known_config_path ──────────────────────────────────────────────

    #[test]
    fn is_known_path_accepts_daemon_log_level() {
        assert!(is_known_config_path(&["daemon", "log_level"]));
    }

    #[test]
    fn is_known_path_accepts_dynamic_sensor_id() {
        assert!(is_known_config_path(&["sensors", "anything", "topic"]));
    }

    #[test]
    fn is_known_path_rejects_unknown_leaf() {
        assert!(!is_known_config_path(&["daemon", "nope"]));
    }

    #[test]
    fn is_known_path_rejects_unknown_root() {
        assert!(!is_known_config_path(&["nope"]));
    }

    #[test]
    fn is_known_path_accepts_screensaver_source_field() {
        assert!(is_known_config_path(&[
            "displays",
            "x",
            "screensaver",
            "source",
            "0",
            "shuffle"
        ]));
    }

    #[test]
    fn is_known_path_rejects_wrong_screensaver_key() {
        assert!(!is_known_config_path(&[
            "displays",
            "x",
            "screensaver",
            "source",
            "0",
            "shufle"
        ]));
    }

    #[test]
    fn is_known_path_empty_rejected() {
        assert!(!is_known_config_path(&[]));
    }

    #[test]
    fn is_known_path_bare_collection_accepted() {
        assert!(is_known_config_path(&["sensors"]));
    }

    #[test]
    fn is_known_path_ladder_index_accepted() {
        assert!(is_known_config_path(&[
            "displays", "x", "ladder", "0", "dwell"
        ]));
    }

    #[test]
    fn is_known_path_non_digit_index_rejected() {
        assert!(!is_known_config_path(&[
            "displays",
            "x",
            "screensaver",
            "source",
            "abc",
            "shuffle"
        ]));
    }

    // M1 — digit-skip must NOT fire after non-array-of-tables keys.
    #[test]
    fn is_known_path_rejects_digit_after_non_array_table() {
        assert!(!is_known_config_path(&["daemon", "0", "log_level"]));
        assert!(!is_known_config_path(&["sensors", "x", "0", "topic"]));
    }

    // N1 — bare array index (no child key) is rejected.
    // This is a deliberate stance: the fn rejects a path that ends on an
    // index because a config patch always targets a leaf key, never an
    // array slot alone.  The TOML walker would accept an empty table entry,
    // but a tighter guard here costs nothing and is defensible.
    #[test]
    fn is_known_path_rejects_bare_ladder_index() {
        assert!(!is_known_config_path(&["displays", "x", "ladder", "0"]));
    }

    // ── [wear] validation ────────────────────────────────────────────────

    fn wear_config(body: &str) -> Config {
        let toml_str = format!("config_version = 1\n[wear]\n{body}");
        toml::from_str(&toml_str).unwrap()
    }

    fn wear_validation_errors(body: &str) -> Vec<ValidationError> {
        let cfg = wear_config(body);
        validate(&cfg, &HashMap::new(), &Credentials::default())
    }

    #[test]
    fn wear_unknown_key_rejected_strict() {
        let dir = std::env::temp_dir().join("dormant-test-wear-unknown-key");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("wear_unknown.toml");
        std::fs::write(&path, "config_version = 1\n[wear]\nbogus = 1\n").unwrap();

        let result = crate::config::load_config(&path, Strictness::Strict);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("wear.bogus"),
            "expected error mentioning wear.bogus, got: {err}"
        );
    }

    #[test]
    fn wear_all_keys_known_in_strict_mode() {
        let dir = std::env::temp_dir().join("dormant-test-wear-known-keys");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("wear_known.toml");
        std::fs::write(
            &path,
            "config_version = 1\n\
             [wear]\n\
             enabled = true\n\
             sample_interval = \"60s\"\n\
             persist_interval = \"5m\"\n\
             read_timeout = \"2s\"\n\
             grid_rows = 9\n\
             grid_cols = 16\n\
             fallback_brightness = 0.5\n\
             screensaver_factor = 0.35\n\
             short_cycle_dwell = \"10m\"\n\
             advisory_after = \"96h\"\n",
        )
        .unwrap();
        assert!(
            crate::config::load_config(&path, Strictness::Strict).is_ok(),
            "all [wear] keys must be in KNOWN_KEYS"
        );
    }

    #[test]
    fn active_sampling_unknown_key_rejected_strict() {
        let dir = std::env::temp_dir().join("dormant-test-active-sampling-unknown-key");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("active_sampling_unknown.toml");
        std::fs::write(
            &path,
            "config_version = 1\n[wear.active_sampling]\nunknown = true\n",
        )
        .unwrap();
        let result = crate::config::load_config(&path, Strictness::Strict);
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("wear.active_sampling.unknown")
        );
    }

    #[test]
    fn output_panel_requires_nonblank_effective_connector() {
        let panel = "config_version = 1\n[displays.monitor]\ncontrollers = ['ddcci']\nblank_mode = 'brightness_zero'\noutput_panel = 'AG326UZD'\n";
        for output in ["output = ''", "output = '   '"] {
            let errors = validate_str(&format!("{panel}{output}\n"));
            assert!(
                errors.iter().any(|error| error.what == "E_CONFIG_INVALID"
                    && error.detail.contains("output_panel requires")),
                "output_panel must reject a blank effective connector ({output}): {errors:?}"
            );
            let errors = validate_str(&format!(
                "{panel}{output}\ncompositor_output = 'HDMI-A-1'\n"
            ));
            assert!(
                errors.is_empty(),
                "compositor_output takes priority: {errors:?}"
            );
        }
    }

    #[test]
    fn output_panel_validation() {
        for (extra, expected) in [
            (
                "output_panel = '   '\noutput = 'HDMI-A-1'",
                Some("must not be empty"),
            ),
            (
                "output_panel = 'AG326UZD'",
                Some("requires output or compositor_output"),
            ),
            ("output_panel = 'AG326UZD'\noutput = 'HDMI-A-1'", None),
            (
                "output_panel = 'AG326UZD'\ncompositor_output = 'HDMI-A-1'",
                None,
            ),
        ] {
            let errors = validate_str(&format!(
                "config_version = 1\n[displays.monitor]\ncontrollers = ['ddcci']\nblank_mode = 'brightness_zero'\n{extra}\n"
            ));
            if let Some(expected) = expected {
                assert_eq!(errors.len(), 1, "{errors:?}");
                assert!(errors[0].detail.contains("monitor"));
                assert!(errors[0].detail.contains(expected), "{errors:?}");
            } else {
                assert_eq!(errors.len(), 0, "{errors:?}");
            }
        }
        let value: toml::Value =
            toml::from_str("[displays.monitor]\noutput_panel = 'AOC'\noutput_panel_typo = 'typo'")
                .unwrap();
        let unknown = collect_unknown_keys(&value);
        assert_eq!(unknown.len(), 1, "{unknown:?}");
        assert_eq!(unknown[0].key_path, "displays.monitor.output_panel_typo");
    }

    #[test]
    fn display_sampling_source_validation_is_strict() {
        let validate_case = |controller: &str,
                             compositor_output: &str,
                             expected_source: &str,
                             source_poll_interval: &str| {
            validate_str(&format!(
                r#"
config_version = 1

[displays.sampled]
controllers = ["{controller}"]
blank_mode = "brightness_zero"
host = "192.168.1.50"
compositor_output = "{compositor_output}"

[displays.sampled.sampling]
expected_source = "{expected_source}"
source_poll_interval = "{source_poll_interval}"
stream_mode = "warm"
"#,
            ))
        };

        for (name, controller, compositor_output, expected_source, interval, detail) in [
            (
                "empty compositor output",
                "samsung-tizen",
                "   ",
                "HDMI 1",
                "15s",
                "compositor_output",
            ),
            (
                "empty expected source",
                "samsung-tizen",
                "DP-1",
                " \\t ",
                "15s",
                "sampling.expected_source",
            ),
            (
                "expected source without samsung-tizen",
                "ddcci",
                "DP-1",
                "HDMI 1",
                "15s",
                "expected_source requires a samsung-tizen controller",
            ),
            (
                "source poll below floor",
                "samsung-tizen",
                "DP-1",
                "HDMI 1",
                "4s",
                "sampling.source_poll_interval",
            ),
            (
                "source poll above ceiling",
                "samsung-tizen",
                "DP-1",
                "HDMI 1",
                "301s",
                "sampling.source_poll_interval",
            ),
        ] {
            let errors = validate_case(controller, compositor_output, expected_source, interval);
            assert_eq!(errors.len(), 1, "{name}: unexpected findings: {errors:?}");
            assert_eq!(errors[0].what, crate::error::E_CONFIG_INVALID, "{name}");
            assert!(
                errors[0].detail.contains(detail),
                "{name}: expected detail containing {detail:?}, got {:?}",
                errors[0].detail
            );
            if name == "expected source without samsung-tizen" {
                assert_eq!(errors[0].detail, detail);
            }
        }

        for interval in ["5s", "300s"] {
            let errors = validate_case("samsung-tizen", "DP-1", "HDMI 1", interval);
            assert!(
                errors.is_empty(),
                "inclusive bound {interval} must pass, got {errors:?}"
            );
        }
    }

    #[test]
    fn known_keys_accept_display_sampling_subtable_and_reject_typo() {
        let typo_key = format!("source_poll_interval{}", 'l');
        for (name, toml_str, expected_unknown) in [
            (
                "declared sampling keys",
                r#"
config_version = 1

[displays.tv]
controllers = ["samsung-tizen"]
blank_mode = "brightness_zero"
compositor_output = "DP-1"

[displays.tv.sampling]
expected_source = "HDMI 1"
source_poll_interval = "15s"
stream_mode = "warm"
"#
                .to_string(),
                Vec::<String>::new(),
            ),
            (
                "sampling key typo",
                format!(
                    r#"
config_version = 1

[displays.tv]
controllers = ["samsung-tizen"]
blank_mode = "brightness_zero"
compositor_output = "DP-1"

[displays.tv.sampling]
expected_source = "HDMI 1"
{typo_key} = "15s"
stream_mode = "warm"
"#
                ),
                vec![format!("displays.tv.sampling.{typo_key}")],
            ),
        ] {
            let value: toml::Value = toml::from_str(&toml_str).unwrap();
            let unknown = collect_unknown_keys(&value);
            let paths = unknown
                .iter()
                .map(|finding| finding.key_path.clone())
                .collect::<Vec<_>>();
            assert_eq!(paths, expected_unknown, "{name}");
        }
    }

    fn active_sampling_validation_errors(body: &str, displays: &str) -> Vec<ValidationError> {
        let toml_str = format!(
            "config_version = 1\n[wear]\nsample_interval = \"10s\"\n[wear.active_sampling]\nenabled = true\n{body}\n{displays}"
        );
        let cfg: Config = toml::from_str(&toml_str).unwrap();
        validate(&cfg, &HashMap::new(), &Credentials::default())
    }

    #[test]
    fn active_sampling_enabled_requires_eligible_sampled_display() {
        for body in ["", "sampled_display = \"missing\"\n"] {
            let errors = active_sampling_validation_errors(
                body,
                "[displays.desk]\ncontrollers = [\"samsung-tizen\"]\nblank_mode = \"brightness_zero\"\n",
            );
            assert!(
                errors
                    .iter()
                    .any(|e| e.what == "E_CONFIG_INVALID" && e.detail.contains("sampled_display"))
            );
        }
    }

    /// A remote-only display that opts into active sampling via
    /// `compositor_output` must also pin `sampling.expected_source` so the
    /// source-gate poller can decide whether the TV's current input is the
    /// one we want to capture from. A local display without any `sampling`
    /// subtable is still valid: the gate is configured per display, and a
    /// digital-pedestal AOC has no remote source exposure to gate on.
    #[test]
    fn active_sampling_remote_display_without_expected_source_is_rejected() {
        let cases: &[(&str, &str, &str, Option<&str>)] = &[
            (
                "remote-no-expected-source",
                "sampled_display = \"tv\"\n[displays.tv.sampling]\nsource_poll_interval = \"5s\"\n",
                "[displays.tv]\ncontrollers = [\"samsung-tizen\"]\nblank_mode = \"brightness_zero\"\nhost = \"tv.local\"\ncompositor_output = \"HDMI-A-1\"\n[displays.aoc]\ncontrollers = [\"ddcci\"]\nblank_mode = \"brightness_zero\"\n",
                Some(
                    "sampled display 'tv' is remote-controlled: sampling requires [displays.tv.sampling] expected_source",
                ),
            ),
            (
                "remote-with-expected-source",
                "sampled_display = \"tv\"\n[displays.tv.sampling]\nexpected_source = \"HDMI4\"\n",
                "[displays.tv]\ncontrollers = [\"samsung-tizen\"]\nblank_mode = \"brightness_zero\"\nhost = \"tv.local\"\ncompositor_output = \"HDMI-A-1\"\n",
                None,
            ),
            (
                "local-no-sampling-table",
                "sampled_display = \"aoc\"\n",
                "[displays.aoc]\ncontrollers = [\"ddcci\"]\nblank_mode = \"brightness_zero\"\n",
                None,
            ),
        ];
        for (label, body, displays, expected_detail) in cases {
            let errors = active_sampling_validation_errors(body, displays);
            match expected_detail {
                Some(detail) => assert!(
                    errors
                        .iter()
                        .any(|e| e.what == "E_CONFIG_INVALID" && e.detail == *detail),
                    "{label}: missing expected detail {detail:?}, got: {errors:?}"
                ),
                None => {
                    assert!(
                        !errors.iter().any(|e| e.what == "E_CONFIG_INVALID"
                            && e.detail.contains("remote-controlled")),
                        "{label}: unexpected remote-controlled error: {errors:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn active_sampling_bounds_are_hard_errors() {
        for (field, value) in [
            ("capture_timeout", "500ms"),
            ("capture_timeout", "31s"),
            ("failure_threshold", "0"),
            ("circuit_reset_after", "29s"),
        ] {
            let assignment = if field == "failure_threshold" {
                format!("sampled_display = \"desk\"\n{field} = {value}\n")
            } else {
                format!("sampled_display = \"desk\"\n{field} = \"{value}\"\n")
            };
            let errors = active_sampling_validation_errors(
                &assignment,
                "[displays.desk]\ncontrollers = [\"ddcci\"]\nblank_mode = \"brightness_zero\"\n",
            );
            assert!(
                errors
                    .iter()
                    .any(|e| e.what == "E_CONFIG_INVALID" && e.detail.contains(field)),
                "expected {field} error: {errors:?}"
            );
        }
    }

    #[test]
    fn active_sampling_short_interval_has_explicit_error() {
        let toml_str = "config_version = 1\n[wear]\nsample_interval = \"1500ms\"\n[wear.active_sampling]\nenabled = true\nsampled_display = \"desk\"\n[displays.desk]\ncontrollers = [\"ddcci\"]\nblank_mode = \"brightness_zero\"\n";
        let cfg: Config = toml::from_str(toml_str).unwrap();
        let errors = validate(&cfg, &HashMap::new(), &Credentials::default());
        let active_sampling_errors: Vec<_> = errors
            .iter()
            .filter(|error| {
                error.detail.contains("active sampling")
                    || error.detail.contains("wear.active_sampling")
            })
            .collect();
        assert_eq!(
            active_sampling_errors.len(),
            1,
            "unexpected active sampling errors: {active_sampling_errors:?}"
        );
        assert_eq!(
            active_sampling_errors[0].detail,
            "sample_interval too short for active sampling (needs >= 2s)"
        );
    }

    #[test]
    fn active_sampling_with_global_wear_disabled_loads_with_one_warning() {
        let raw = "config_version = 1\n[wear]\nenabled = false\n[wear.active_sampling]\nenabled = true\nsampled_display = \"desk\"\n[displays.desk]\ncontrollers = [\"ddcci\"]\nblank_mode = \"brightness_zero\"\n";
        let (cfg, warnings) = crate::config::load_config_from_str(raw, Strictness::Strict).unwrap();
        assert!(!cfg.wear.enabled);
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].key_path, "wear.active_sampling");
        assert!(warnings[0].message.contains("wear.enabled"));
    }

    #[test]
    fn wear_defaults_accepted_with_no_errors() {
        let errors = wear_validation_errors("");
        assert!(
            errors.is_empty(),
            "default [wear] section must validate cleanly, got: {:?}",
            errors.iter().map(ToString::to_string).collect::<Vec<_>>()
        );
    }

    #[test]
    fn wear_sample_interval_floor_accepts_5s() {
        let errors = wear_validation_errors("sample_interval = \"5s\"\n");
        assert!(
            !errors.iter().any(|e| e.detail.contains("sample_interval")),
            "5s sample_interval (the floor) must be accepted, got: {:?}",
            errors
        );
    }

    #[test]
    fn wear_sample_interval_below_floor_rejected() {
        let errors = wear_validation_errors("sample_interval = \"4s\"\n");
        assert!(
            errors
                .iter()
                .any(|e| e.what == "E_CONFIG_INVALID" && e.detail.contains("sample_interval")),
            "sample_interval below 5s floor must be rejected, got: {:?}",
            errors
        );
    }

    #[test]
    fn wear_persist_shorter_than_sample_rejected() {
        let errors =
            wear_validation_errors("sample_interval = \"5m\"\npersist_interval = \"1m\"\n");
        assert!(
            errors.iter().any(|e| e.detail.contains("persist_interval")),
            "persist_interval < sample_interval must be rejected, got: {:?}",
            errors
        );
    }

    #[test]
    fn wear_persist_equal_to_sample_accepted() {
        let errors =
            wear_validation_errors("sample_interval = \"5m\"\npersist_interval = \"5m\"\n");
        assert!(
            !errors.iter().any(|e| e.detail.contains("persist_interval")),
            "persist_interval == sample_interval must be accepted, got: {:?}",
            errors
        );
    }

    #[test]
    fn wear_read_timeout_floor_accepts_500ms() {
        let errors = wear_validation_errors("read_timeout = \"500ms\"\n");
        assert!(
            !errors.iter().any(|e| e.detail.contains("read_timeout")),
            "500ms read_timeout (the floor) must be accepted, got: {:?}",
            errors
        );
    }

    #[test]
    fn wear_read_timeout_below_floor_rejected() {
        let errors = wear_validation_errors("read_timeout = \"100ms\"\n");
        assert!(
            errors
                .iter()
                .any(|e| e.what == "E_CONFIG_INVALID" && e.detail.contains("read_timeout")),
            "read_timeout below 500ms floor must be rejected, got: {:?}",
            errors
        );
    }

    #[test]
    fn wear_grid_rows_in_range_accepted() {
        for rows in [4, 64] {
            let errors = wear_validation_errors(&format!("grid_rows = {rows}\n"));
            assert!(
                !errors.iter().any(|e| e.detail.contains("grid_rows")),
                "grid_rows = {rows} (edge of 4..=64) must be accepted, got: {:?}",
                errors
            );
        }
    }

    #[test]
    fn wear_grid_rows_out_of_range_rejected() {
        for rows in [3, 65] {
            let errors = wear_validation_errors(&format!("grid_rows = {rows}\n"));
            assert!(
                errors
                    .iter()
                    .any(|e| e.what == "E_CONFIG_INVALID" && e.detail.contains("grid_rows")),
                "grid_rows = {rows} (outside 4..=64) must be rejected, got: {:?}",
                errors
            );
        }
    }

    #[test]
    fn wear_grid_cols_in_range_accepted() {
        for cols in [4, 64] {
            let errors = wear_validation_errors(&format!("grid_cols = {cols}\n"));
            assert!(
                !errors.iter().any(|e| e.detail.contains("grid_cols")),
                "grid_cols = {cols} (edge of 4..=64) must be accepted, got: {:?}",
                errors
            );
        }
    }

    #[test]
    fn wear_grid_cols_out_of_range_rejected() {
        for cols in [3, 65] {
            let errors = wear_validation_errors(&format!("grid_cols = {cols}\n"));
            assert!(
                errors
                    .iter()
                    .any(|e| e.what == "E_CONFIG_INVALID" && e.detail.contains("grid_cols")),
                "grid_cols = {cols} (outside 4..=64) must be rejected, got: {:?}",
                errors
            );
        }
    }

    #[test]
    fn wear_fallback_brightness_in_range_accepted() {
        for b in ["0.0", "1.0"] {
            let errors = wear_validation_errors(&format!("fallback_brightness = {b}\n"));
            assert!(
                !errors
                    .iter()
                    .any(|e| e.detail.contains("fallback_brightness")),
                "fallback_brightness = {b} (edge of 0.0..=1.0) must be accepted, got: {:?}",
                errors
            );
        }
    }

    #[test]
    fn wear_fallback_brightness_out_of_range_rejected() {
        let errors = wear_validation_errors("fallback_brightness = 1.5\n");
        assert!(
            errors
                .iter()
                .any(|e| e.what == "E_CONFIG_INVALID" && e.detail.contains("fallback_brightness")),
            "fallback_brightness outside 0.0..=1.0 must be rejected, got: {:?}",
            errors
        );
    }

    #[test]
    fn wear_screensaver_factor_in_range_accepted() {
        for f in ["0.0", "1.0"] {
            let errors = wear_validation_errors(&format!("screensaver_factor = {f}\n"));
            assert!(
                !errors
                    .iter()
                    .any(|e| e.detail.contains("screensaver_factor")),
                "screensaver_factor = {f} (edge of 0.0..=1.0) must be accepted, got: {:?}",
                errors
            );
        }
    }

    #[test]
    fn wear_screensaver_factor_out_of_range_rejected() {
        let errors = wear_validation_errors("screensaver_factor = -0.1\n");
        assert!(
            errors
                .iter()
                .any(|e| e.what == "E_CONFIG_INVALID" && e.detail.contains("screensaver_factor")),
            "screensaver_factor outside 0.0..=1.0 must be rejected, got: {:?}",
            errors
        );
    }

    #[test]
    fn wear_short_cycle_dwell_floor_accepts_1m() {
        let errors = wear_validation_errors("short_cycle_dwell = \"1m\"\n");
        assert!(
            !errors
                .iter()
                .any(|e| e.detail.contains("short_cycle_dwell")),
            "1m short_cycle_dwell (the floor) must be accepted, got: {:?}",
            errors
        );
    }

    #[test]
    fn wear_short_cycle_dwell_below_floor_rejected() {
        let errors = wear_validation_errors("short_cycle_dwell = \"30s\"\n");
        assert!(
            errors
                .iter()
                .any(|e| e.what == "E_CONFIG_INVALID" && e.detail.contains("short_cycle_dwell")),
            "short_cycle_dwell below 1m floor must be rejected, got: {:?}",
            errors
        );
    }

    #[test]
    fn wear_advisory_after_floor_accepts_1h() {
        let errors = wear_validation_errors("advisory_after = \"1h\"\n");
        assert!(
            !errors.iter().any(|e| e.detail.contains("advisory_after")),
            "1h advisory_after (the floor) must be accepted, got: {:?}",
            errors
        );
    }

    #[test]
    fn wear_advisory_after_below_floor_rejected() {
        let errors = wear_validation_errors("advisory_after = \"30m\"\n");
        assert!(
            errors
                .iter()
                .any(|e| e.what == "E_CONFIG_INVALID" && e.detail.contains("advisory_after")),
            "advisory_after below 1h floor must be rejected, got: {:?}",
            errors
        );
    }

    // ── displays.<id>.screensaver.shift_px / shift_interval ────────────────

    fn config_with_shift(shift_px: u8, shift_interval: &str) -> Config {
        let toml_str = format!(
            "config_version = 1\n\
             [displays.d1]\n\
             controllers = [\"kwin-dpms\"]\n\
             blank_mode = \"power_off\"\n\
             [displays.d1.screensaver]\n\
             trigger = \"vacancy\"\n\
             shift_px = {shift_px}\n\
             shift_interval = \"{shift_interval}\"\n\
             [[displays.d1.screensaver.source]]\n\
             path = \"/tmp/img.png\"\n"
        );
        toml::from_str(&toml_str).unwrap()
    }

    #[test]
    fn shift_keys_known_in_strict_mode() {
        let dir = std::env::temp_dir().join("dormant-test-shift-keys-known");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("shift_keys.toml");
        std::fs::write(
            &path,
            "config_version = 1\n\
             [displays.d1]\n\
             controllers = [\"kwin-dpms\"]\n\
             blank_mode = \"power_off\"\n\
             [displays.d1.screensaver]\n\
             trigger = \"vacancy\"\n\
             shift_px = 2\n\
             shift_interval = \"120s\"\n\
             [[displays.d1.screensaver.source]]\n\
             path = \"/tmp/img.png\"\n",
        )
        .unwrap();
        assert!(
            crate::config::load_config(&path, Strictness::Strict).is_ok(),
            "shift_px and shift_interval must be in KNOWN_KEYS"
        );
    }

    #[test]
    fn shift_px_in_range_accepted() {
        let cfg = config_with_shift(8, "120s");
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        assert!(
            !errors.iter().any(|e| e.detail.contains("shift_px")),
            "shift_px = 8 (the ceiling) must be accepted, got: {:?}",
            errors
        );
    }

    #[test]
    fn shift_px_out_of_range_rejected() {
        let cfg = config_with_shift(20, "120s");
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        assert!(
            errors
                .iter()
                .any(|e| e.what == "E_CONFIG_INVALID" && e.detail.contains("shift_px")),
            "shift_px above 8 must be rejected, got: {:?}",
            errors
        );
    }

    #[test]
    fn shift_interval_floor_accepts_10s() {
        let cfg = config_with_shift(2, "10s");
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        assert!(
            !errors.iter().any(|e| e.detail.contains("shift_interval")),
            "shift_interval = 10s (the floor) must be accepted, got: {:?}",
            errors
        );
    }

    #[test]
    fn shift_interval_below_floor_rejected() {
        let cfg = config_with_shift(2, "5s");
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        assert!(
            errors
                .iter()
                .any(|e| e.what == "E_CONFIG_INVALID" && e.detail.contains("shift_interval")),
            "shift_interval below 10s floor must be rejected, got: {:?}",
            errors
        );
    }

    // ── [notifications] validation ──────────────────────────────────────

    fn notifications_config(body: &str) -> Config {
        let toml_str = format!("config_version = 1\n[notifications]\n{body}");
        toml::from_str(&toml_str).unwrap()
    }

    fn notifications_validation_errors(body: &str) -> Vec<ValidationError> {
        let cfg = notifications_config(body);
        validate(&cfg, &HashMap::new(), &Credentials::default())
    }

    #[test]
    fn notifications_all_keys_known_in_strict_mode() {
        let dir = std::env::temp_dir().join("dormant-test-notifications-keys-known");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("notifications_full.toml");
        std::fs::write(
            &path,
            "config_version = 1\n\
             [notifications]\n\
             enabled = true\n\
             wake_attempt_threshold = 3\n\
             cooldown = \"15m\"\n\
             notify_recovery = true\n",
        )
        .unwrap();
        assert!(
            crate::config::load_config(&path, Strictness::Strict).is_ok(),
            "all [notifications] keys must be in KNOWN_KEYS"
        );
    }

    #[test]
    fn notifications_unknown_key_rejected_strict() {
        let dir = std::env::temp_dir().join("dormant-test-notifications-unknown-key");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("notifications_unknown.toml");
        std::fs::write(&path, "config_version = 1\n[notifications]\nbogus = 1\n").unwrap();

        let result = crate::config::load_config(&path, Strictness::Strict);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("notifications.bogus"),
            "expected error mentioning notifications.bogus, got: {err}"
        );
    }

    #[test]
    fn notifications_defaults_accepted_with_no_errors() {
        let errors = notifications_validation_errors("");
        assert!(
            errors.is_empty(),
            "default [notifications] section must validate cleanly, got: {:?}",
            errors.iter().map(ToString::to_string).collect::<Vec<_>>()
        );
    }

    #[test]
    fn notifications_threshold_zero_rejected() {
        let errors = notifications_validation_errors("wake_attempt_threshold = 0\n");
        assert!(
            errors.iter().any(
                |e| e.what == "E_CONFIG_INVALID" && e.detail.contains("wake_attempt_threshold")
            ),
            "wake_attempt_threshold = 0 must be rejected, got: {:?}",
            errors
        );
    }

    #[test]
    fn notifications_threshold_one_accepted() {
        let errors = notifications_validation_errors("wake_attempt_threshold = 1\n");
        assert!(
            !errors
                .iter()
                .any(|e| e.detail.contains("wake_attempt_threshold")),
            "wake_attempt_threshold = 1 (the floor) must be accepted, got: {:?}",
            errors
        );
    }

    #[test]
    fn notifications_cooldown_floor() {
        let errors = notifications_validation_errors("cooldown = \"10s\"\n");
        assert!(
            errors
                .iter()
                .any(|e| e.what == "E_CONFIG_INVALID" && e.detail.contains("cooldown")),
            "cooldown = 10s (below the 1m floor) must be rejected, got: {:?}",
            errors
        );
    }

    #[test]
    fn notifications_cooldown_at_floor_accepted() {
        let errors = notifications_validation_errors("cooldown = \"1m\"\n");
        assert!(
            !errors.iter().any(|e| e.detail.contains("cooldown")),
            "cooldown = 1m (the floor) must be accepted, got: {:?}",
            errors
        );
    }

    // ── [watchdog] validation ─────────────────────────────────────────────

    #[test]
    fn watchdog_defaults_when_section_absent() {
        let (cfg, warnings) = load_str("config_version = 1\n").unwrap();
        assert_eq!(warnings, Vec::<super::super::schema::Warning>::new());
        // Literal values, NOT the defaults:: consts — comparing against the
        // same symbol that produced the value would be tautological and
        // couldn't catch a drifted const (spec §7 pins true / true / 5m).
        assert!(cfg.watchdog.lkg_enabled);
        assert!(cfg.watchdog.lkg_rollback_enabled);
        assert_eq!(
            cfg.watchdog.stability_window,
            std::time::Duration::from_secs(5 * 60)
        );
    }

    #[test]
    fn watchdog_defaults_when_section_empty() {
        let (cfg, warnings) = load_str("config_version = 1\n[watchdog]\n").unwrap();
        assert_eq!(warnings, Vec::<super::super::schema::Warning>::new());
        // Literal values — see watchdog_defaults_when_section_absent.
        assert!(cfg.watchdog.lkg_enabled);
        assert!(cfg.watchdog.lkg_rollback_enabled);
        assert_eq!(
            cfg.watchdog.stability_window,
            std::time::Duration::from_secs(5 * 60)
        );
    }

    #[test]
    fn watchdog_stability_window_below_floor_rejected() {
        let errors = validate_str("config_version = 1\n[watchdog]\nstability_window = \"10s\"\n");
        assert!(
            errors
                .iter()
                .any(|e| e.what == "E_CONFIG_INVALID" && e.detail.contains("stability_window")),
            "stability_window = 10s (below the 30s floor) must be rejected, got: {:?}",
            errors
        );
    }

    #[test]
    fn watchdog_stability_window_at_floor_accepted() {
        let errors = validate_str("config_version = 1\n[watchdog]\nstability_window = \"30s\"\n");
        assert!(
            !errors.iter().any(|e| e.detail.contains("stability_window")),
            "stability_window = 30s (the floor) must be accepted, got: {:?}",
            errors
        );
    }

    #[test]
    fn watchdog_all_keys_known_in_strict_mode() {
        let toml_str = "config_version = 1\n\
             [watchdog]\n\
             lkg_enabled = true\n\
             lkg_rollback_enabled = true\n\
             stability_window = \"5m\"\n";
        assert!(
            load_str_strict(toml_str).is_ok(),
            "all [watchdog] keys must be in KNOWN_KEYS"
        );
    }

    #[test]
    fn watchdog_unknown_key_rejected_strict() {
        let result = load_str_strict("config_version = 1\n[watchdog]\nbogus = 1\n");
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("watchdog.bogus"),
            "expected error mentioning watchdog.bogus, got: {err}"
        );
    }

    // ── [sensors.<id>] availability_* validation ────────────────────────────

    fn availability_config(toml_str: &str) -> Config {
        toml::from_str(toml_str).unwrap()
    }

    fn availability_validation_errors(toml_str: &str) -> Vec<ValidationError> {
        let cfg = availability_config(toml_str);
        validate(&cfg, &HashMap::new(), &Credentials::default())
    }

    #[test]
    fn availability_literals_must_differ() {
        let errs = availability_validation_errors(
            r#"
config_version = 1
[sensors.desk]
type = "mqtt"
broker_url = "tcp://localhost:1883"
topic = "zigbee2mqtt/desk"
availability_payload_online = "x"
availability_payload_offline = "x"
"#,
        );
        assert!(
            errs.iter()
                .any(|e| e.what == "E_CONFIG_INVALID" && e.detail.contains("availability_payload")),
            "expected an availability_payload error, got: {:?}",
            errs
        );
    }

    #[test]
    fn availability_topic_colliding_with_state_topic_rejected() {
        // F10 — sensor a's state topic ("t1") is the same string as sensor b's
        // (explicit) availability topic, on the same broker.
        let errs = availability_validation_errors(
            r#"
config_version = 1
[sensors.a]
type = "mqtt"
broker_url = "tcp://localhost:1883"
topic = "t1"

[sensors.b]
type = "mqtt"
broker_url = "tcp://localhost:1883"
topic = "t2"
availability_topic = "t1"
"#,
        );
        assert!(
            errs.iter()
                .any(|e| e.what == "E_CONFIG_INVALID" && e.detail.contains("availability_topic")),
            "expected an availability_topic collision error, got: {:?}",
            errs
        );
    }

    #[test]
    fn shared_availability_topic_divergent_literals_rejected_identical_accepted() {
        // F9 — two sensors on the same broker sharing one availability_topic.
        // Divergent literal pairs are rejected...
        let errs = availability_validation_errors(
            r#"
config_version = 1
[sensors.a]
type = "mqtt"
broker_url = "tcp://localhost:1883"
topic = "sensors/a"
availability_topic = "shared/avail"
availability_payload_online = "up"
availability_payload_offline = "down"

[sensors.b]
type = "mqtt"
broker_url = "tcp://localhost:1883"
topic = "sensors/b"
availability_topic = "shared/avail"
availability_payload_online = "online"
availability_payload_offline = "offline"
"#,
        );
        assert!(
            errs.iter()
                .any(|e| e.what == "E_CONFIG_INVALID" && e.detail.contains("shared/avail")),
            "expected a divergent-literals error for the shared availability topic, got: {:?}",
            errs
        );

        // ...identical literal pairs are accepted.
        let errs = availability_validation_errors(
            r#"
config_version = 1
[sensors.a]
type = "mqtt"
broker_url = "tcp://localhost:1883"
topic = "sensors/a"
availability_topic = "shared/avail"
availability_payload_online = "up"
availability_payload_offline = "down"

[sensors.b]
type = "mqtt"
broker_url = "tcp://localhost:1883"
topic = "sensors/b"
availability_topic = "shared/avail"
availability_payload_online = "up"
availability_payload_offline = "down"
"#,
        );
        assert!(
            !errs
                .iter()
                .any(|e| e.detail.contains("shared/avail") && e.detail.contains("divergent")),
            "identical literal pairs on a shared availability_topic must not error, got: {:?}",
            errs
        );
    }

    #[test]
    fn availability_topic_empty_string_rejected() {
        let errs = availability_validation_errors(
            r#"
config_version = 1
[sensors.desk]
type = "mqtt"
broker_url = "tcp://localhost:1883"
topic = "zigbee2mqtt/desk"
availability_topic = ""
"#,
        );
        assert!(
            errs.iter()
                .any(|e| e.what == "E_CONFIG_INVALID" && e.detail.contains("availability_topic")),
            "empty availability_topic must be rejected, got: {:?}",
            errs
        );
    }

    #[test]
    fn availability_topic_collision_via_default_derivation_rejected() {
        // F10 via the DEFAULT-DERIVED path — neither sensor sets an explicit
        // `availability_topic`. Sensor a's state topic is literally the
        // string sensor b's availability topic derives to
        // (`derive_availability_topic("t1") == "t1/availability"`), so the
        // collision must be detected purely through derivation, not through
        // an explicit override. This is the case the reviewer's mutation
        // (breaking `derive_availability_topic`'s string form) must kill.
        let errs = availability_validation_errors(
            r#"
config_version = 1
[sensors.a]
type = "mqtt"
broker_url = "tcp://localhost:1883"
topic = "t1/availability"

[sensors.b]
type = "mqtt"
broker_url = "tcp://localhost:1883"
topic = "t1"
"#,
        );
        assert!(
            errs.iter().any(|e| e.what == "E_CONFIG_INVALID"
                && e.detail.contains("'b'")
                && e.detail.contains("t1/availability")
                && e.detail.contains("collides with a state topic")),
            "sensor b's DEFAULT-derived availability topic ('t1/availability') colliding with \
             sensor a's literal state topic must be rejected, got: {:?}",
            errs
        );
    }

    #[test]
    fn shared_derived_availability_topic_divergent_literals_rejected() {
        // F9 via the DEFAULT-DERIVED path — neither sensor sets an explicit
        // `availability_topic`; both share the same state topic
        // ("sensors/shared"), so both derive to the same availability topic
        // ("sensors/shared/availability"). A shared state topic on one
        // broker is not itself rejected by validate_sensors, so this
        // isolates the F9 divergent-literals check to the derived path.
        let errs = availability_validation_errors(
            r#"
config_version = 1
[sensors.a]
type = "mqtt"
broker_url = "tcp://localhost:1883"
topic = "sensors/shared"
availability_payload_online = "up"
availability_payload_offline = "down"

[sensors.b]
type = "mqtt"
broker_url = "tcp://localhost:1883"
topic = "sensors/shared"
availability_payload_online = "online"
availability_payload_offline = "offline"
"#,
        );
        assert!(
            errs.iter().any(|e| e.what == "E_CONFIG_INVALID"
                && e.detail.contains("sensors/shared/availability")),
            "two sensors sharing a purely DEFAULT-derived availability topic with divergent \
             literals must be rejected, got: {:?}",
            errs
        );
    }

    #[test]
    fn availability_topic_same_string_different_brokers_not_collided() {
        // F10 cross-broker independence — the same topic string used as
        // sensor a's state topic on broker-x and sensor b's explicit
        // availability_topic on broker-y must NOT collide: broker grouping
        // (`by_broker`) structurally isolates them. Mirrors the reviewer's
        // ad hoc probe (T1-review.md, finding S2).
        let errs = availability_validation_errors(
            r#"
config_version = 1
[sensors.a]
type = "mqtt"
broker_url = "tcp://broker-x:1883"
topic = "t1"

[sensors.b]
type = "mqtt"
broker_url = "tcp://broker-y:1883"
topic = "t2"
availability_topic = "t1"
"#,
        );
        assert!(
            errs.is_empty(),
            "same topic string on two different brokers must not collide, got: {:?}",
            errs
        );
    }

    #[test]
    fn keys_on_ha_sensor_load_and_are_ignored() {
        // F7 — the availability_* keys live in the shared `sensors.` known-key
        // bucket (not per-variant), so setting them on an `ha` sensor loads
        // without a strict-mode unknown-key rejection. HaSensorCfg has no such
        // fields, so serde simply drops them on deserialization — no
        // availability behavior applies to `ha` sensors. Pinning that HONEST
        // behavior here (not pretending the config layer rejects it).
        let toml_str = r#"
config_version = 1
[sensors.h]
type = "ha"
url = "ws://ha.local:8123/api/websocket"
entity = "binary_sensor.x"
availability_topic = "whatever"
availability_payload_online = "up"
availability_payload_offline = "down"
"#;
        let value: toml::Value = toml::from_str(toml_str).unwrap();
        let unknown = collect_unknown_keys(&value);
        assert!(
            unknown.is_empty(),
            "availability_* keys must be structurally known under sensors., got {:?}",
            unknown
        );

        let cfg: Config = toml::from_str(toml_str).unwrap();
        match &cfg.sensors["h"] {
            crate::config::schema::SensorConfig::Ha(_) => {} // field dropped, as expected
            other => panic!("expected Ha sensor, got {other:?}"),
        }
    }

    // ── Task 1: STRUCTURAL_RESERVED_NAMES + predicate refactor (P1/P10) ────

    #[test]
    fn structural_reserved_names_contains_all_five() {
        for n in ["weights", "source", "ladder", "blank_data", "wake_data"] {
            assert!(
                STRUCTURAL_RESERVED_NAMES.contains(&n),
                "STRUCTURAL_RESERVED_NAMES missing {n}"
            );
        }
        assert_eq!(STRUCTURAL_RESERVED_NAMES.len(), 5);
    }

    // Byte-identical behavior pins for the refactored predicates (existing
    // unknown-key-walker tests above — passthrough_data_subkeys_not_flagged
    // et al. — already exercise these indirectly; these pin the raw fns).
    #[test]
    fn is_weights_level_matches_dot_weights_suffix_only() {
        assert!(is_weights_level(&["zones", "media", "weights"]));
        assert!(!is_weights_level(&["zones", "media", "weightsx"]));
        assert!(!is_weights_level(&["weights"]));
    }

    #[test]
    fn is_array_of_tables_parent_matches_ladder_and_source_suffixes() {
        assert!(is_array_of_tables_parent(&["displays", "tv", "ladder"]));
        assert!(is_array_of_tables_parent(&[
            "displays",
            "tv",
            "screensaver",
            "source"
        ]));
        assert!(!is_array_of_tables_parent(&["displays", "tv", "laddery"]));
    }

    #[test]
    fn is_passthrough_data_key_exact_equality_only() {
        assert!(is_passthrough_data_key("blank_data"));
        assert!(is_passthrough_data_key("wake_data"));
        assert!(!is_passthrough_data_key("blank_data_extra"));
        assert!(!is_passthrough_data_key("wake_data2"));
    }

    // Cross-predicate non-overlap pins (P10) — an accidental broadening (e.g.
    // a shared blanket loop instead of per-predicate consts) fails HERE, at
    // the unit where it would be introduced, not downstream.
    #[test]
    fn is_weights_level_rejects_ladder_suffix() {
        assert!(!is_weights_level(&["displays", "x", "ladder"]));
    }

    #[test]
    fn is_array_of_tables_parent_rejects_weights_suffix() {
        assert!(!is_array_of_tables_parent(&["displays", "x", "weights"]));
    }

    #[test]
    fn is_passthrough_data_key_rejects_near_miss_suffix() {
        assert!(!is_passthrough_data_key("blank_data_extra"));
        // Both broadening directions (reviewer pin): a prefix-style broadening
        // is caught above; an ends_with-style broadening is caught here.
        assert!(!is_passthrough_data_key("evil_blank_data"));
        assert!(!is_passthrough_data_key("x.wake_data"));
    }

    // Each predicate's accepted names ⊆ STRUCTURAL_RESERVED_NAMES, ENUMERATED
    // EXPLICITLY BY NAME per predicate (cold-gate Gemini Should) — a unit
    // test cannot reflectively discover a predicate function it was never
    // told about, so a genuinely NEW 7th predicate needs its own enumerated
    // test line added here at write time; this is not automatic discovery.
    #[test]
    fn weights_level_accepted_names_are_subset_of_structural_reserved_names() {
        // Single-name enumeration (not a loop, clippy::single_element_loop) —
        // still an explicit, by-name pin, not a reference to the const it
        // checks against.
        assert!(STRUCTURAL_RESERVED_NAMES.contains(&"weights"));
    }

    #[test]
    fn array_of_tables_parent_accepted_names_are_subset_of_structural_reserved_names() {
        for n in ["ladder", "source"] {
            assert!(STRUCTURAL_RESERVED_NAMES.contains(&n));
        }
    }

    #[test]
    fn passthrough_data_key_accepted_names_are_subset_of_structural_reserved_names() {
        for n in ["blank_data", "wake_data"] {
            assert!(STRUCTURAL_RESERVED_NAMES.contains(&n));
        }
    }

    // ── Task 1: daemon.entity_crud_enabled / pairing_enabled / pair_timeout ─
    // `load_str`/`load_str_strict`/`validate_str` live at the audio-test
    // module above (merge-resolved — byte-identical duplicates collapsed).

    #[test]
    fn daemon_section_absent_uses_literal_defaults() {
        // [daemon] entirely absent — Config::daemon's #[serde(default)] must
        // produce DaemonConfig::default(). Literal pins, NOT compared against
        // defaults::* consts — a comparison against the same const the impl
        // reads from would be a tautology unable to catch a wrong literal in
        // either the const or the Default impl.
        let (cfg, _warnings) = load_str("config_version = 1\n").unwrap();
        assert!(cfg.daemon.entity_crud_enabled);
        assert!(cfg.daemon.pairing_enabled);
        assert_eq!(cfg.daemon.pair_timeout, Duration::from_secs(120));
        assert_eq!(
            cfg.daemon.generation_barrier_ack_timeout,
            Duration::from_secs(2)
        );
    }

    #[test]
    fn daemon_section_present_but_empty_uses_literal_defaults() {
        // [daemon] present with zero keys. DaemonConfig::socket_path is
        // `Option<PathBuf>` with no `#[serde(default)]` attribute (checked
        // against the live struct, per the plan's "test what's true"
        // instruction) — TOML/serde treats a missing Option field as None
        // without one (the same pattern already relied on by DisplayConfig's
        // `output`/`host`/etc. fields), so an empty `[daemon]` table still
        // deserializes cleanly.
        let (cfg, _warnings) = load_str("config_version = 1\n[daemon]\n").unwrap();
        assert!(cfg.daemon.entity_crud_enabled);
        assert!(cfg.daemon.pairing_enabled);
        assert_eq!(cfg.daemon.pair_timeout, Duration::from_secs(120));
    }

    #[test]
    fn pair_timeout_floor_29s_rejected() {
        let errors = validate_str("config_version = 1\n[daemon]\npair_timeout = \"29s\"\n");
        assert!(
            errors
                .iter()
                .any(|e| e.what == "E_CONFIG_INVALID" && e.detail.contains("pair_timeout")),
            "pair_timeout below the 30s floor must be rejected, got: {:?}",
            errors
        );
    }

    #[test]
    fn pair_timeout_floor_30s_accepted() {
        let errors = validate_str("config_version = 1\n[daemon]\npair_timeout = \"30s\"\n");
        assert!(
            !errors.iter().any(|e| e.detail.contains("pair_timeout")),
            "pair_timeout = 30s (the floor) must be accepted, got: {:?}",
            errors
        );
    }

    #[test]
    fn pair_timeout_ceiling_300s_accepted() {
        let errors = validate_str("config_version = 1\n[daemon]\npair_timeout = \"300s\"\n");
        assert!(
            !errors.iter().any(|e| e.detail.contains("pair_timeout")),
            "pair_timeout = 300s (the ceiling) must be accepted, got: {:?}",
            errors
        );
    }

    #[test]
    fn pair_timeout_ceiling_301s_rejected() {
        let errors = validate_str("config_version = 1\n[daemon]\npair_timeout = \"301s\"\n");
        assert!(
            errors
                .iter()
                .any(|e| e.what == "E_CONFIG_INVALID" && e.detail.contains("pair_timeout")),
            "pair_timeout above the 300s ceiling must be rejected, got: {:?}",
            errors
        );
    }

    #[test]
    fn daemon_new_keys_accepted_in_strict_mode() {
        let result = load_str_strict(
            "config_version = 1\n\
             [daemon]\n\
             entity_crud_enabled = false\n\
             pairing_enabled = false\n\
             pair_timeout = \"60s\"\n",
        );
        assert!(
            result.is_ok(),
            "the three new daemon keys must be in KNOWN_KEYS, got: {:?}",
            result.err()
        );
        let (cfg, _warnings) = result.unwrap();
        assert!(!cfg.daemon.entity_crud_enabled);
        assert!(!cfg.daemon.pairing_enabled);
        assert_eq!(cfg.daemon.pair_timeout, Duration::from_secs(60));
    }

    #[test]
    fn generation_barrier_ack_timeout_is_accepted_in_strict_mode() {
        let (cfg, _warnings) = load_str_strict(
            "config_version = 1\n\
             [daemon]\n\
             generation_barrier_ack_timeout = \"50ms\"\n",
        )
        .expect("generation barrier timeout is a known daemon key");
        assert_eq!(
            cfg.daemon.generation_barrier_ack_timeout,
            Duration::from_millis(50)
        );
    }

    #[test]
    fn generation_barrier_ack_timeout_zero_is_rejected() {
        let errors =
            validate_str("config_version = 1\n[daemon]\ngeneration_barrier_ack_timeout = \"0s\"\n");
        assert!(
            errors.iter().any(|error| {
                error.what == "E_CONFIG_INVALID"
                    && error.detail.contains("generation_barrier_ack_timeout")
            }),
            "zero generation barrier acknowledgement timeout must be rejected, got: {errors:?}"
        );
    }

    // ── Task 4: daemon.doctor_wake_settle (#34) ─────────────────────────────

    #[test]
    fn doctor_wake_settle_absent_uses_literal_default() {
        // [daemon] entirely absent — literal pin, not compared against
        // defaults::DOCTOR_WAKE_SETTLE (same tautology concern as the
        // pair_timeout default test above).
        let (cfg, _warnings) = load_str("config_version = 1\n").unwrap();
        assert_eq!(cfg.daemon.doctor_wake_settle, Duration::from_secs(3));
    }

    #[test]
    fn doctor_wake_settle_floor_99ms_rejected() {
        let errors = validate_str("config_version = 1\n[daemon]\ndoctor_wake_settle = \"99ms\"\n");
        assert!(
            errors
                .iter()
                .any(|e| e.what == "E_CONFIG_INVALID" && e.detail.contains("doctor_wake_settle")),
            "doctor_wake_settle below the 100ms floor must be rejected, got: {:?}",
            errors
        );
    }

    #[test]
    fn doctor_wake_settle_floor_100ms_accepted() {
        let errors = validate_str("config_version = 1\n[daemon]\ndoctor_wake_settle = \"100ms\"\n");
        assert!(
            !errors
                .iter()
                .any(|e| e.detail.contains("doctor_wake_settle")),
            "doctor_wake_settle = 100ms (the floor) must be accepted, got: {:?}",
            errors
        );
    }

    #[test]
    fn doctor_wake_settle_ceiling_30s_accepted() {
        let errors = validate_str("config_version = 1\n[daemon]\ndoctor_wake_settle = \"30s\"\n");
        assert!(
            !errors
                .iter()
                .any(|e| e.detail.contains("doctor_wake_settle")),
            "doctor_wake_settle = 30s (the ceiling) must be accepted, got: {:?}",
            errors
        );
    }

    #[test]
    fn doctor_wake_settle_ceiling_30s_1ms_rejected() {
        let errors =
            validate_str("config_version = 1\n[daemon]\ndoctor_wake_settle = \"30001ms\"\n");
        assert!(
            errors
                .iter()
                .any(|e| e.what == "E_CONFIG_INVALID" && e.detail.contains("doctor_wake_settle")),
            "doctor_wake_settle above the 30s ceiling must be rejected, got: {:?}",
            errors
        );
    }

    #[test]
    fn doctor_wake_settle_accepted_in_strict_mode_and_known_keys() {
        let result = load_str_strict(
            "config_version = 1\n\
             [daemon]\n\
             doctor_wake_settle = \"5s\"\n",
        );
        assert!(
            result.is_ok(),
            "doctor_wake_settle must be in KNOWN_KEYS, got: {:?}",
            result.err()
        );
        let (cfg, _warnings) = result.unwrap();
        assert_eq!(cfg.daemon.doctor_wake_settle, Duration::from_secs(5));
    }

    // ── Task 5: daemon.macos_idle_frozen_polls / macos_idle_sanity_cap /
    //    macos_idle_startup_grace ──────────────────────────────────────────

    #[test]
    fn macos_idle_frozen_polls_floor_1_rejected() {
        let errors = validate_str("config_version = 1\n[daemon]\nmacos_idle_frozen_polls = 1\n");
        assert!(
            errors
                .iter()
                .any(|e| e.what == "E_CONFIG_INVALID"
                    && e.detail.contains("macos_idle_frozen_polls")),
            "macos_idle_frozen_polls below the floor of 2 must be rejected, got: {:?}",
            errors
        );
    }

    #[test]
    fn macos_idle_frozen_polls_floor_2_accepted() {
        let errors = validate_str("config_version = 1\n[daemon]\nmacos_idle_frozen_polls = 2\n");
        assert!(
            !errors
                .iter()
                .any(|e| e.detail.contains("macos_idle_frozen_polls")),
            "macos_idle_frozen_polls = 2 (the floor) must be accepted, got: {:?}",
            errors
        );
    }

    #[test]
    fn macos_idle_sanity_cap_zero_rejected() {
        let errors = validate_str("config_version = 1\n[daemon]\nmacos_idle_sanity_cap = \"0s\"\n");
        assert!(
            errors
                .iter()
                .any(|e| e.what == "E_CONFIG_INVALID"
                    && e.detail.contains("macos_idle_sanity_cap")),
            "macos_idle_sanity_cap = 0 must be rejected, got: {:?}",
            errors
        );
    }

    #[test]
    fn macos_idle_sanity_cap_positive_accepted() {
        let errors = validate_str("config_version = 1\n[daemon]\nmacos_idle_sanity_cap = \"1s\"\n");
        assert!(
            !errors
                .iter()
                .any(|e| e.detail.contains("macos_idle_sanity_cap")),
            "macos_idle_sanity_cap > 0 must be accepted, got: {:?}",
            errors
        );
    }

    #[test]
    fn macos_idle_startup_grace_zero_rejected() {
        let errors =
            validate_str("config_version = 1\n[daemon]\nmacos_idle_startup_grace = \"0s\"\n");
        assert!(
            errors
                .iter()
                .any(|e| e.what == "E_CONFIG_INVALID"
                    && e.detail.contains("macos_idle_startup_grace")),
            "macos_idle_startup_grace = 0 must be rejected, got: {:?}",
            errors
        );
    }

    #[test]
    fn macos_idle_startup_grace_positive_accepted() {
        let errors =
            validate_str("config_version = 1\n[daemon]\nmacos_idle_startup_grace = \"1s\"\n");
        assert!(
            !errors
                .iter()
                .any(|e| e.detail.contains("macos_idle_startup_grace")),
            "macos_idle_startup_grace > 0 must be accepted, got: {:?}",
            errors
        );
    }

    #[test]
    fn macos_idle_keys_accepted_in_strict_mode_and_known_keys() {
        let result = load_str_strict(
            "config_version = 1\n\
             [daemon]\n\
             idle_source = \"macos\"\n\
             macos_idle_frozen_polls = 4\n\
             macos_idle_sanity_cap = \"12h\"\n\
             macos_idle_startup_grace = \"5s\"\n",
        );
        assert!(
            result.is_ok(),
            "the three macos_idle_* keys must be in KNOWN_KEYS, got: {:?}",
            result.err()
        );
        let (cfg, _warnings) = result.unwrap();
        assert_eq!(cfg.daemon.macos_idle_frozen_polls, 4);
        assert_eq!(
            cfg.daemon.macos_idle_sanity_cap,
            Duration::from_secs(12 * 60 * 60)
        );
        assert_eq!(cfg.daemon.macos_idle_startup_grace, Duration::from_secs(5));
    }

    #[test]
    fn macos_idle_defaults_pass_validation() {
        // The shipped defaults (3 polls / 24h / 15s) must themselves be
        // valid — a default that fails its own validator would brick every
        // config that doesn't touch these keys.
        let errors = validate_str("config_version = 1\n");
        assert!(
            !errors.iter().any(|e| e.detail.contains("macos_idle")),
            "the macos_idle_* defaults must pass validation, got: {:?}",
            errors
        );
    }

    #[test]
    fn coordination_poll_interval_below_floor_rejected() {
        let errors =
            validate_str("config_version = 1\n[coordination]\npoll_interval = \"999ms\"\n");
        assert!(
            errors
                .iter()
                .any(|error| error.what == crate::error::E_CONFIG_INVALID)
        );
    }

    #[test]
    fn coordination_state_poll_interval_absent_with_large_poll_interval_passes() {
        // Regression: a fixed 30s default would sit below poll_interval=60s and
        // fail validation. The absent key must resolve to max(30s, poll_interval)
        // and pass.
        let errors = validate_str("config_version = 1\n[coordination]\npoll_interval = \"60s\"\n");
        assert!(
            !errors
                .iter()
                .any(|error| error.detail.contains("state_poll_interval")),
            "absent state_poll_interval with poll_interval=60s should pass, got {errors:?}"
        );
    }

    #[test]
    fn coordination_state_poll_interval_explicit_below_poll_interval_rejected() {
        let errors = validate_str(
            "config_version = 1\n[coordination]\npoll_interval = \"10s\"\nstate_poll_interval = \"5s\"\n",
        );
        assert!(
            errors
                .iter()
                .any(|error| error.detail.contains("state_poll_interval")),
            "expected state_poll_interval validation error, got {errors:?}"
        );
    }

    #[test]
    fn coordination_state_poll_interval_explicit_equal_to_poll_interval_accepted() {
        let errors = validate_str(
            "config_version = 1\n[coordination]\npoll_interval = \"2s\"\nstate_poll_interval = \"2s\"\n",
        );
        assert!(
            !errors
                .iter()
                .any(|error| error.detail.contains("state_poll_interval")),
            "state_poll_interval == poll_interval should be accepted, got {errors:?}"
        );
    }

    #[test]
    fn coordination_loss_confirmations_outside_bounds_rejected() {
        // Floor (0): would commit on no observation at all. Ceiling (>10): would
        // deadlock a real handoff behind a 20s+ ceiling on a 2s poll.
        for (value, label) in [(0u32, "zero"), (11u32, "above ceiling")] {
            let errors = validate_str(&format!(
                "config_version = 1\n[coordination]\nloss_confirmations = {value}\n"
            ));
            assert!(
                errors
                    .iter()
                    .any(|error| error.what == crate::error::E_CONFIG_INVALID
                        && error.detail.contains("loss_confirmations")
                        && error.detail.contains("1..=10")),
                "{label} loss_confirmations={value} must be rejected, got {errors:?}"
            );
        }
        for value in [1u32, 3, 10] {
            let errors = validate_str(&format!(
                "config_version = 1\n[coordination]\nloss_confirmations = {value}\n"
            ));
            assert!(
                !errors
                    .iter()
                    .any(|error| error.detail.contains("loss_confirmations")),
                "loss_confirmations={value} must be accepted, got {errors:?}"
            );
        }
    }

    #[test]
    fn coordination_flap_settings_enforce_bounds() {
        for (key, value, expected) in [
            ("flap_window", "\"999ms\"", "flap_window"),
            ("flap_settle", "\"999ms\"", "flap_settle"),
            ("flap_threshold", "1", "flap_threshold"),
        ] {
            let errors = validate_str(&format!(
                "config_version = 1\n[coordination]\n{key} = {value}\n"
            ));
            assert!(
                errors.iter().any(|error| {
                    error.what == crate::error::E_CONFIG_INVALID && error.detail.contains(expected)
                }),
                "{key}={value} must be rejected with E_CONFIG_INVALID, got {errors:?}"
            );
        }

        let errors = validate_str(
            "config_version = 1\n[coordination]\npoll_interval = \"2s\"\nflap_window = \"2s\"\nflap_settle = \"2s\"\nflap_threshold = 2\n",
        );
        assert!(
            !errors.iter().any(|error| error.detail.contains("flap_")),
            "boundary flap settings must be accepted, got {errors:?}"
        );
    }

    #[test]
    fn coordination_reprobe_settings_enforce_bounds() {
        let errors = validate_str(
            "config_version = 1\n[coordination]\nreprobe_failure_threshold = 0\nreprobe_interval = \"1s\"\n",
        );
        assert!(errors.iter().any(|error| {
            error.detail.contains("reprobe_failure_threshold") && error.detail.contains("1..=10")
        }));
        assert!(
            errors
                .iter()
                .any(|error| error.detail.contains("reprobe_interval")
                    && error.detail.contains("poll_interval"))
        );

        let errors =
            validate_str("config_version = 1\n[coordination]\nreprobe_interval = \"121s\"\n");
        assert!(errors.iter().any(|error| {
            error.detail.contains("reprobe_interval") && error.detail.contains("maximum")
        }));
    }

    // (dead pairing/bind tests removed — the validated fields no longer exist)

    #[test]
    fn shared_display_requires_input_code() {
        let errors = validate_str(
            "config_version = 1\n[displays.desk]\ncontrollers = [\"ddcci\"]\nblank_mode = \"power_off\"\nscope = \"shared\"\n",
        );
        assert!(
            errors
                .iter()
                .any(|error| error.what == crate::error::E_CONFIG_INVALID)
        );
    }

    #[test]
    fn private_display_rejects_shared_input_code() {
        let errors = validate_str(
            "config_version = 1\n[displays.desk]\ncontrollers = [\"ddcci\"]\nblank_mode = \"power_off\"\nshared_input_code = 15\n",
        );
        assert!(
            errors
                .iter()
                .any(|error| error.what == crate::error::E_CONFIG_INVALID)
        );
    }

    #[test]
    fn shared_display_requires_input_source_reader_capability() {
        let errors = validate_str(
            "config_version = 1\n[displays.desk]\ncontrollers = [\"command\"]\nblank_mode = \"power_off\"\nmodes = [\"power_off\"]\nscope = \"shared\"\nshared_input_code = 15\n",
        );
        assert!(
            errors
                .iter()
                .any(|error| error.what == crate::error::E_CONFIG_INVALID)
        );
    }

    #[test]
    fn shared_display_accepts_reader_in_fallback_position() {
        let errors = validate_str(
            "config_version = 1\n[displays.desk]\ncontrollers = [\"command\", \"ddcci\"]\nblank_mode = \"power_off\"\nmodes = [\"power_off\"]\nblank_command = \"true\"\nwake_command = \"true\"\nscope = \"shared\"\nshared_input_code = 15\n",
        );
        assert_eq!(
            errors,
            Vec::<ValidationError>::new(),
            "unexpected errors: {errors:?}"
        );
    }

    // ── KVM direct-write config tests ───────────────────────────────────────

    #[test]
    fn kvm_direct_write_defaults_activity_follow_arm_after_and_cooldown() {
        // The new [coordination] keys must have literal defaults in defaults.rs.
        // This test will FAIL on step 2 (fields not yet added to CoordinationConfig).
        let cfg = crate::config::Config {
            config_version: 1,
            ..valid_full_config()
        };
        assert!(!cfg.coordination.activity_follow);
        assert_eq!(cfg.coordination.arm_after, Duration::from_secs(7));
        assert_eq!(cfg.coordination.cooldown, Duration::from_secs(3));
    }

    #[test]
    fn kvm_direct_write_peer_keys_accepted_in_strict_mode() {
        // shared_peer_input_code and shared_peer_input_write_code must be known keys.
        // This test will FAIL on step 2 (fields not yet on DisplayConfig).
        let config = "config_version = 1\n[displays.main]\ncontrollers = [\"ddcci\"]\nscope = \"shared\"\nshared_input_code = 15\nshared_peer_input_code = 16\nshared_peer_input_write_code = 0x15\nblank_mode = \"power_off\"\n";
        let value: toml::Value = toml::from_str(config).unwrap();
        assert!(
            collect_unknown_keys(&value).is_empty(),
            "peer keys must be known in strict mode"
        );
    }

    #[test]
    fn kvm_direct_write_coordination_keys_accepted_in_strict_mode() {
        // Every coordination key must be registered in the strict-mode tree.
        let config = "config_version = 1\n[coordination]\nreprobe_failure_threshold = 3\nreprobe_interval = \"30s\"\nactivity_follow = true\narm_after = \"7s\"\ncooldown = \"3s\"\n";
        let value: toml::Value = toml::from_str(config).unwrap();
        assert!(
            collect_unknown_keys(&value).is_empty(),
            "new coordination keys must be known in strict mode"
        );
        assert!(
            validate_str(config).is_empty(),
            "new coordination keys must validate cleanly"
        );
    }

    #[test]
    fn kvm_direct_write_peer_write_requires_shared_scope() {
        // shared_peer_input_write_code on a private display must be rejected.
        let cfg = crate::config::Config {
            config_version: 1,
            displays: IndexMap::from([(
                "main".into(),
                crate::config::DisplayConfig {
                    controllers: vec!["ddcci".into()],
                    scope: crate::config::DisplayScope::Private,
                    shared_input_code: Some(15),
                    shared_peer_input_write_code: Some(0x15),
                    blank_mode: Some(BlankMode::PowerOff),
                    ..base_display_cfg()
                },
            )]),
            ..valid_full_config()
        };
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        assert!(
            errors.iter().any(|error| {
                error.what == crate::error::E_CONFIG_INVALID
                    && error.detail.contains("shared_peer_input")
            }),
            "peer write on private display must be rejected: {errors:?}"
        );
    }

    #[test]
    fn kvm_direct_write_peer_write_requires_local_read_code() {
        // shared_peer_input_write_code without shared_input_code must be rejected.
        let cfg = crate::config::Config {
            config_version: 1,
            displays: IndexMap::from([(
                "main".into(),
                crate::config::DisplayConfig {
                    controllers: vec!["ddcci".into()],
                    scope: crate::config::DisplayScope::Shared,
                    shared_input_code: None,
                    shared_peer_input_write_code: Some(0x15),
                    blank_mode: Some(BlankMode::PowerOff),
                    ..base_display_cfg()
                },
            )]),
            ..valid_full_config()
        };
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        assert!(
            errors.iter().any(|error| {
                error.what == crate::error::E_CONFIG_INVALID
                    && error.detail.contains("shared_peer_input_write_code")
                    && error.detail.contains("shared_input_code")
            }),
            "peer write without local read must be rejected: {errors:?}"
        );
    }

    #[test]
    fn kvm_direct_write_peer_write_requires_input_source_writer() {
        // A shared display with peer write but no input-source-capable controller
        // in its chain must be rejected.
        let cfg = crate::config::Config {
            config_version: 1,
            displays: IndexMap::from([(
                "main".into(),
                crate::config::DisplayConfig {
                    controllers: vec!["command".into()],
                    scope: crate::config::DisplayScope::Shared,
                    shared_input_code: Some(15),
                    shared_peer_input_write_code: Some(0x15),
                    blank_mode: Some(BlankMode::PowerOff),
                    modes: Some(vec![BlankMode::PowerOff]),
                    blank_command: Some("true".into()),
                    wake_command: Some("true".into()),
                    ..base_display_cfg()
                },
            )]),
            ..valid_full_config()
        };
        let errors = validate_with_input_source_readers(
            &cfg,
            &test_capabilities(),
            &HashSet::from(["ddcci".to_string()]),
            &test_creds(),
        );
        assert!(
            errors.iter().any(|error| {
                error.what == crate::error::E_CONFIG_INVALID && error.detail.contains("peer")
            }),
            "peer write without input-source controller must be rejected: {errors:?}"
        );
    }

    #[test]
    fn kvm_direct_write_peer_read_without_peer_write_is_invalid() {
        // shared_peer_input_code without shared_peer_input_write_code must be rejected.
        let cfg = crate::config::Config {
            config_version: 1,
            displays: IndexMap::from([(
                "main".into(),
                crate::config::DisplayConfig {
                    controllers: vec!["ddcci".into()],
                    scope: crate::config::DisplayScope::Shared,
                    shared_input_code: Some(15),
                    shared_peer_input_code: Some(16),
                    input_lock: None,
                    input_lock_topic: None,
                    blank_mode: Some(BlankMode::PowerOff),
                    ..base_display_cfg()
                },
            )]),
            ..valid_full_config()
        };
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        assert!(
            errors.iter().any(|error| {
                error.what == crate::error::E_CONFIG_INVALID
                    && error.detail.contains("shared_peer_input_code")
                    && error.detail.contains("shared_peer_input_write_code")
            }),
            "peer read without peer write must be rejected: {errors:?}"
        );
    }

    #[test]
    fn kvm_direct_write_peer_write_without_peer_read_is_accepted() {
        // shared_peer_input_write_code without shared_peer_input_code is
        // accepted (degraded verification).
        let cfg = crate::config::Config {
            config_version: 1,
            displays: IndexMap::from([(
                "main".into(),
                crate::config::DisplayConfig {
                    controllers: vec!["ddcci".into()],
                    scope: crate::config::DisplayScope::Shared,
                    shared_input_code: Some(15),
                    shared_peer_input_write_code: Some(0x15),
                    blank_mode: Some(BlankMode::PowerOff),
                    ..base_display_cfg()
                },
            )]),
            rules: IndexMap::new(),
            ..valid_full_config()
        };
        let errors = validate_with_input_source_readers(
            &cfg,
            &test_capabilities(),
            &HashSet::from(["ddcci".to_string()]),
            &test_creds(),
        );
        assert!(
            errors.is_empty(),
            "peer write without peer read must be accepted: {errors:?}"
        );
    }

    #[test]
    fn presence_hold_time_uses_sensor_stale_timeout_over_daemon_default() {
        let errors = validate_str(
            r#"
config_version = 1
[daemon]
stale_sensor_timeout = "10s"
[sensors.short]
type = "usb-ld2410"
port = "/dev/ttyUSB0"
kind = "presence"
hold_time = "9s"
stale_timeout = "8s"
[sensors.long]
type = "usb-ld2410"
port = "/dev/ttyUSB1"
kind = "presence"
hold_time = "12s"
stale_timeout = "12s"
"#,
        );
        assert_eq!(
            errors.len(),
            1,
            "only the shorter override rejects its hold"
        );
        assert!(
            errors[0]
                .detail
                .contains("sensor 'short' hold_time 9s exceeds effective stale_timeout 8s"),
            "expected a hold_time error for the short override, got {errors:?}"
        );
    }

    #[test]
    fn strict_config_accepts_explicit_unavailable_policy() {
        let result = load_str_strict(
            r#"
config_version = 1
[sensors.motion]
type = "usb-ld2410"
port = "/dev/ttyUSB0"
[zones.room]
members = ["motion"]
mode = "any"
unavailable_policy = "absent"
"#,
        );
        assert!(
            result.is_ok(),
            "explicit unavailable_policy is a known key: {result:?}"
        );
        let (cfg, _) = result.unwrap();
        assert_eq!(
            cfg.zones["room"].unavailable_policy,
            crate::zone::UnavailablePolicy::Absent
        );
    }

    #[test]
    fn coordination_accepts_poll_floor_and_reprobe_ceiling() {
        let errors = validate_str(
            "config_version = 1\n[coordination]\npoll_interval = '1s'\nreprobe_interval = '120s'\n",
        );
        assert!(
            errors.is_empty(),
            "poll_interval at 1s and reprobe_interval at 120s must be accepted: {errors:?}"
        );
        let errors = validate_str(
            "config_version = 1\n[coordination]\npoll_interval = '30s'\nreprobe_interval = '30s'\n",
        );
        assert!(
            errors.is_empty(),
            "reprobe_interval equal to poll_interval must be accepted: {errors:?}"
        );
    }

    #[test]
    fn hook_timeouts_accept_inclusive_limits() {
        let display = "config_version = 1\n[displays.main]\ncontrollers = ['ddcci']\nscope = 'shared'\nshared_input_code = 1\nblank_mode = 'power_off'\n[displays.main.hooks]\n";
        let errors = validate_str(&format!("{display}timeout = '99ms'\n"));
        assert!(
            errors.iter().any(|error| error
                .detail
                .contains("hooks.timeout 99ms is below the minimum of 100ms")),
            "aggregate timeout below 100ms must be rejected: {errors:?}"
        );
        let errors = validate_str(&format!(
            "{display}timeout = '100ms'\nbefore_acquire = [{{ command = ['true'], timeout = '100ms' }}]\n"
        ));
        assert!(
            errors.is_empty(),
            "aggregate and action timeouts at 100ms must be accepted: {errors:?}"
        );
    }

    #[test]
    fn ha_passthrough_requires_ha_token() {
        let cfg: Config = toml::from_str(
            r#"
config_version = 1
[displays.panel]
controllers = ["ha-passthrough"]
blank_mode = "power_off"
modes = ["power_off"]
ha_url = "http://ha.local"
blank_service = "switch.turn_off"
wake_service = "switch.turn_on"
"#,
        )
        .unwrap();
        let errors = validate(&cfg, &test_capabilities(), &Credentials::default());
        assert!(
            errors.iter().any(|error| {
                error.what == "missing credential"
                    && error.detail.contains("uses ha-passthrough but no ha_token")
            }),
            "HA passthrough without ha_token must be rejected: {errors:?}"
        );
        let errors = validate(&cfg, &test_capabilities(), &test_creds());
        assert!(
            errors.is_empty(),
            "HA passthrough with a token must pass: {errors:?}"
        );
    }

    #[test]
    fn ladder_checks_capability_of_intermediate_power_off_stage() {
        let errors = validate_str(
            r#"
config_version = 1
[sensors.radar]
type = "usb-ld2410"
port = "/dev/ttyUSB0"
[zones.room]
members = ["radar"]
mode = "any"
[displays.panel]
controllers = ["macos-gamma-black"]
output = "cg:14ed8345-6f61-4302-84d9-274c3c216047"
ladder = [{ kind = "power_off", dwell = "1s" }, { kind = "brightness_zero" }]
[rules.blank]
zone = "room"
displays = ["panel"]
"#,
        );
        assert!(
            errors
                .iter()
                .any(|error| error.what == "unsupported blank mode"
                    && error.detail.contains("ladder stage PowerOff")),
            "unsupported power_off must be rejected even before the terminal stage: {errors:?}"
        );
    }

    #[test]
    fn disabled_active_sampling_needs_no_suspension_warning() {
        let cfg = wear_config("enabled = false\n[wear.active_sampling]\nenabled = false\n");
        let warnings = collect_active_sampling_warnings(&cfg);
        assert!(
            warnings.is_empty(),
            "disabled active sampling must not warn about suspension: {warnings:?}"
        );
    }

    #[test]
    fn strict_walk_checks_display_id_named_like_passthrough_key() {
        let result = load_str_strict(
            "config_version = 1\n[displays.blank_data]\ncontrollers = ['ddcci']\nblank_mode = 'power_off'\noutput_pnael = 'Example'\n",
        );
        assert!(
            matches!(&result, Err(crate::error::DormantError::ConfigUnknownKey { key_path })
                if key_path == "displays.blank_data.output_pnael"),
            "blank_data is a display ID here, so its typo must be rejected: {result:?}"
        );
    }

    #[test]
    fn unknown_parent_does_not_match_display_ladder_key_pattern() {
        let value = toml::from_str("[otherkey.room.ladder]\nkind_typo = 'power_off'").unwrap();
        let unknown = collect_unknown_keys(&value);
        assert_eq!(unknown.len(), 1, "only the unknown root needs a warning");
        assert_eq!(unknown[0].key_path, "otherkey");
    }

    #[test]
    fn degraded_blank_mode_must_be_supported_by_controller() {
        let errors = validate_str(
            "config_version = 1\n[displays.panel]\ncontrollers = ['kwin-dpms']\nblank_mode = 'power_off'\ndegraded_mode = 'brightness_zero'\n",
        );
        assert!(
            errors
                .iter()
                .any(|error| error.what == "unsupported degraded mode"
                    && error.detail.contains("BrightnessZero")),
            "unsupported degraded mode must be rejected: {errors:?}"
        );
    }

    #[test]
    fn validator_rejects_display_without_any_blank_mode() {
        let errors =
            validate_str("config_version = 1\n[displays.panel]\ncontrollers = ['ddcci']\n");
        assert!(
            errors.iter().any(|error| error.what == "empty ladder"),
            "direct validation must reject a display with no blank mode or ladder: {errors:?}"
        );
    }

    #[test]
    fn wake_guard_flag_matches_platform_support() {
        for skip in [false, true] {
            let action = toml::from_str(&format!(
                "command = ['true']\nskip_if_display_awake = {skip}\n"
            ))
            .unwrap();
            let mut errors = Vec::new();
            validate_hook_action(
                "panel",
                "before_acquire",
                0,
                &action,
                defaults::HOOK_TOTAL_TIMEOUT,
                false,
                &mut errors,
            );
            if skip && !cfg!(target_os = "macos") {
                assert!(
                    errors
                        .iter()
                        .any(|error| error.detail.contains("skip_if_display_awake is macOS-only"))
                );
            } else {
                assert!(
                    errors.is_empty(),
                    "hook with skip_if_display_awake={skip} must be accepted: {errors:?}"
                );
            }
        }
    }

    #[test]
    fn shared_availability_rejects_one_literal_mismatch_among_three_sensors() {
        let errors = availability_validation_errors(
            r#"
config_version = 1
[sensors.a]
type = "mqtt"
broker_url = "tcp://localhost:1883"
topic = "shared"
[sensors.b]
type = "mqtt"
broker_url = "tcp://localhost:1883"
topic = "shared"
availability_payload_online = "up"
[sensors.c]
type = "mqtt"
broker_url = "tcp://localhost:1883"
topic = "shared"
"#,
        );
        assert!(
            errors.iter().any(|error| error
                .detail
                .contains("shares availability_topic 'shared/availability'")
                && error.detail.contains("divergent literals")),
            "one mismatched online literal among three sensors must be rejected: {errors:?}"
        );
    }

    #[test]
    fn coordination_accepts_valid_modified_hotkey() {
        for hotkey in ["Control+F12", "Control+-"] {
            let errors = validate_str(&format!(
                "config_version = 1\n[keymap]\nclaim_hotkey = '{hotkey}'\n"
            ));
            assert!(errors.is_empty(), "{hotkey} must be accepted: {errors:?}");
        }
    }

    #[test]
    fn publish_discovery_prefix_rejects_mqtt_wildcards() {
        let errors = validate_str(
            "config_version = 1\n[publish]\nenabled = true\nbroker_url = 'tcp://localhost:1883'\ndiscovery_prefix = 'home/+'\n",
        );
        assert!(
            errors.iter().any(|error| error
                .detail
                .contains("publish.discovery_prefix must not contain MQTT wildcards")),
            "discovery_prefix with a plus wildcard must be rejected: {errors:?}"
        );
    }

    #[test]
    fn active_sampling_accepts_capture_timeout_at_inclusive_bounds() {
        let display = "[displays.panel]\ncontrollers = ['ddcci']\nblank_mode = 'power_off'\noutput = 'DP-1'\n";
        for (sample, capture) in [("5s", "1s"), ("60s", "30s")] {
            let errors = validate_str(&format!(
                "config_version = 1\n[wear]\nsample_interval = '{sample}'\n[wear.active_sampling]\nenabled = true\nsampled_display = 'panel'\ncapture_timeout = '{capture}'\ncircuit_reset_after = '30s'\n{display}"
            ));
            assert!(
                errors.is_empty(),
                "sample {sample} and capture timeout {capture} must be accepted: {errors:?}"
            );
        }
        let errors = validate_str(&format!(
            "config_version = 1\n[wear]\nsample_interval = '10s'\n[wear.active_sampling]\nenabled = true\nsampled_display = 'panel'\ncapture_timeout = '6s'\n{display}"
        ));
        assert!(
            errors
                .iter()
                .any(|error| error.detail.contains("half of wear.sample_interval")),
            "capture above half the sample interval must be rejected: {errors:?}"
        );
    }

    #[test]
    fn active_sampling_short_interval_reports_only_relevant_constraints() {
        let display = "[displays.panel]\ncontrollers = ['ddcci']\nblank_mode = 'power_off'\noutput = 'DP-1'\n";
        for (sample, expected_capture_error) in [("1s", false), ("2s", true)] {
            let errors = validate_str(&format!(
                "config_version = 1\n[wear]\nsample_interval = '{sample}'\n[wear.active_sampling]\nenabled = true\nsampled_display = 'panel'\ncapture_timeout = '2s'\n{display}"
            ));
            assert_eq!(
                errors
                    .iter()
                    .any(|error| error.detail.contains("too short for active sampling")),
                sample == "1s",
                "the active sampling floor itself is 2s: {errors:?}"
            );
            assert_eq!(
                errors
                    .iter()
                    .any(|error| error.detail.contains("half of wear.sample_interval")),
                expected_capture_error,
                "the half-interval constraint applies only from 2s: {errors:?}"
            );
        }
    }

    #[test]
    fn shared_display_accepts_different_explicit_local_read_and_write_codes() {
        let errors = validate_str(
            "config_version = 1\n[displays.panel]\ncontrollers = ['ddcci']\nblank_mode = 'power_off'\nscope = 'shared'\nshared_input_code = 17\nshared_input_write_code = 21\n",
        );
        assert!(
            errors.is_empty(),
            "an explicit write code alongside its read code must be accepted: {errors:?}"
        );
    }

    #[cfg(feature = "render")]
    #[test]
    fn screensaver_accepts_url_only_source() {
        let errors = validate_str(
            r#"
config_version = 1
[sensors.radar]
type = "usb-ld2410"
port = "/dev/ttyUSB0"
[zones.room]
mode = "any"
members = ["radar"]
[displays.panel]
controllers = ["ddcci"]
output = "DP-1"
ladder = [{ kind = "render_screensaver" }]
[displays.panel.screensaver]
source = [{ urls = ["https://example.com/image.jpg"] }]
[rules.blank]
zone = "room"
displays = ["panel"]
"#,
        );
        assert!(
            errors.is_empty(),
            "screensaver with a URL and no local path must be accepted: {errors:?}"
        );
    }
}
