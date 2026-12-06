//! Panel-wear tracker: daemon-lifetime task that samples display state on a
//! schedule, attributes brightness-weighted on-time to a per-display
//! [`WearLedger`] grid, persists ledgers to disk, and publishes
//! [`DaemonEvent::WearSnapshot`] / [`DaemonEvent::CompensationAdvisory`]
//! events over the front control channel.
//!
//! ## Split (P6 — a pure fn cannot call async `read_state`)
//!
//! - `collect_samples` — ASYNC SHELL: reads panel state (sampler priority,
//!   bounded by `read_timeout`) for whichever displays are currently in the
//!   `active` phase (the only phase where the attribution table needs a real
//!   brightness reading).
//! - `tick` — GENUINELY PURE: zero I/O, zero tokio. Given the current
//!   [`StateSnapshot`], this round's samples, config, and wall-clock time, it
//!   mutates the in-memory `TrackerState` (attribution, dwell tracking,
//!   advisory latch, persist-due bookkeeping) and returns a list of
//!   `TrackerAction`s for the shell to execute (file I/O, event-bus publish,
//!   usage-hours seeding).
//!
//! Ledger *creation* (loading an existing file, corrupt-file recovery,
//! future-schema-version read-only mode) is impure (file I/O) and lives in
//! `load_or_create_ledger`, called by the shell the first time a display is
//! observed — `tick` itself never touches the filesystem.
//!
//! ## Native brightness scale (T7 review M2)
//!
//! [`brightness_norm`] needs the controller's native top-of-scale value
//! (100 for DDC/CI, 50 for Samsung port-1516 `backlightControl`). Per
//! display, `ensure_ledgers_loaded` derives this from the display's
//! configured `controllers` list (already in scope — no new `WearConfig`
//! field or trait method needed) via `native_max_for` and stores it in
//! `TrackerState::native_max`, which `tick` consults per display instead of
//! a single hardcoded constant. Without this, a Samsung panel's wear was
//! systematically halved (`backlight=25` on a 0..=50 scale read as `25/100
//! = 0.25` instead of `0.5`).
//!
//! ## Panel identity (T7 review M1)
//!
//! Spec §3's `WearIdentity` exists so a `[displays.*]` config rename or two
//! differently-named configs for the same panel don't orphan (or collide
//! with) an existing ledger. `ensure_ledgers_loaded` prefers
//! `CommandSink::wear_identity()` — ddcci's EDID identity with a serial,
//! samsung's `"samsung:<host>"` — over the sanitized config display key,
//! falling back to the config key only for controllers with no panel-
//! derived identity (`command`, `kwin-dpms`, `ha-passthrough`). The
//! DDC/CI falls back to its bus identity without a serial. The
//! resolved key is cached in `TrackerState::storage_key` and used
//! consistently for the ledger filename, `WearIdentity.key`, and the
//! shared [`WearHandle`] map key.

#[cfg(feature = "render")]
use std::collections::VecDeque;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dormant_core::config::schema::{Config, WearConfig};
use dormant_core::observation::{DaemonObservation, ObservationHub};
use dormant_core::rules::{ControlMsg, DaemonEvent, StageInfo, StateSnapshot};
use dormant_core::spatial_grid::{LUMA_GRID_COLS, LUMA_GRID_ROWS, LumaGrid, resample_area};
use dormant_core::traits::{CommandSink, PanelState};
#[cfg(feature = "render")]
use dormant_core::types::ScreensaverItemReport;
use dormant_core::types::{DisplayId, StageKind, Tick};
use dormant_core::wear::{
    PanelType, WEAR_SCHEMA_VERSION, WearAttributionMode, WearHandle, WearIdentity, WearLedger,
    advisory_active, brightness_norm, hours_since_effective_dwell, ledger_adoption_key,
    ledger_identity_key, sanitize_identity_key,
};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::active_sampler::{LatestGrids, SampledGrid, SamplerStatuses};

/// DDC/CI-shaped native brightness top-of-scale — the default for every
/// display whose controller list does not include `samsung-tizen` (see
/// `native_max_for` and the module docs, T7 review M2).
const NATIVE_MAX_DEFAULT: u16 = 100;

/// Samsung port-1516 `backlightControl` native brightness top-of-scale
/// (T7 review M2 — spec §3's `brightness_norm` doc: "DDC max 100, Samsung
/// max 50").
const NATIVE_MAX_SAMSUNG: u16 = 50;

/// Per-display native brightness top-of-scale (T7 review M2): a display
/// whose configured `controllers` list includes `samsung-tizen` reads its
/// backlight on the 0..=50 scale; every other controller (DDC/CI `0x10`,
/// or a controller with no brightness readback at all) uses the DDC/CI-
/// shaped 0..=100 scale.
fn native_max_for(controllers: &[String]) -> u16 {
    if controllers.iter().any(|c| c == "samsung-tizen") {
        NATIVE_MAX_SAMSUNG
    } else {
        NATIVE_MAX_DEFAULT
    }
}

/// Dependencies the wear tracker needs, handed in by `app.rs` at daemon
/// startup.
pub struct WearTrackerDeps {
    /// Live config, so the tracker reacts to `[wear]` edits (enable/disable,
    /// interval changes, grid resize) across reloads without a restart.
    pub config_rx: watch::Receiver<Arc<Config>>,
    /// Front ctl channel — rides the `GenerationRouter`'s pause/queue/release
    /// across generation swaps, exactly like `AppHandle`'s sender.
    pub ctl_tx: mpsc::Sender<ControlMsg>,
    /// Current generation's executor map, republished by `app.rs` on every
    /// install/rollback and emptied immediately before teardown so the
    /// tracker never calls into a dead executor mid-swap.
    pub executors_rx: watch::Receiver<Arc<HashMap<DisplayId, Arc<dyn CommandSink>>>>,
    /// Shared ledger map for concurrent readers (IPC/WebUI).
    pub handle: WearHandle,
    /// Latest privacy-preserving screen samples, keyed by their sampler owner.
    pub latest_grids: LatestGrids,
    /// Latest per-display sampler lifecycle states for uniform fallback tags.
    pub sampler_statuses: SamplerStatuses,
    /// Latest heat snapshots exposed to render sessions, when rendering is enabled.
    #[cfg(feature = "render")]
    pub heat_snapshots: dormant_render::HeatSnapshotHandle,
    /// Daemon-lifetime cancellation token.
    pub cancel: CancellationToken,
    /// The wear state directory, resolved ONCE and synchronously by
    /// `app.rs` (as the App's own `state_dir.join("wear")`, where
    /// `state_dir` is set at build time via `with_state_dir` /
    /// `with_boot_source` / the `paths::state_dir()` default) before this
    /// tracker is spawned — never re-derived here.
    ///
    /// #47 fix: the tracker previously called `wear_state_dir()` itself,
    /// inside the detached `tokio::spawn`ed task, at first-tick time — a
    /// SECOND, unsynchronized read of the same process-global env var
    /// `App::start` had already consulted moments earlier. Under test
    /// concurrency (every App-building test spawns a tracker; `wear.enabled`
    /// defaults to `true`, see `defaults.rs`), an unrelated test's tracker
    /// could have its own env-dependent read land inside a DIFFERENT test's
    /// `wear_env_lock`-protected `XDG_STATE_HOME` mutation window and get
    /// redirected into that other test's temp directory, writing a real
    /// `wear-mon.json` there. Resolving the directory synchronously in
    /// `App::start`, before any `.await` and before the tracker task even
    /// exists, and threading the resulting `PathBuf` through this struct
    /// closes that window entirely: nothing in `wear_tracker.rs` ever reads
    /// an env var again.
    pub dir: std::path::PathBuf,
    /// Daemon-local diagnostics for corrupt ledger recovery.
    pub observations: ObservationHub,
    /// Render-side item reports, in the same pause-aware monotonic domain as
    /// [`Tick`].
    #[cfg(feature = "render")]
    pub item_journal: crate::app::CurrentItemJournal,
}

/// Spawn the wear tracker. Runs until `deps.cancel` fires.
#[must_use]
pub fn spawn(deps: WearTrackerDeps) -> tokio::task::JoinHandle<()> {
    #[cfg(feature = "render")]
    {
        let cfg = deps.config_rx.borrow().clone();
        let now = Tick::now().0;
        // Give the first sample window a clear baseline without replacing render history.
        let span = Duration::from_secs(cfg.wear.sample_interval.as_secs().max(1));
        let observed_at = now.checked_sub(span).unwrap_or(now);
        if let Ok(mut journal) = deps.item_journal.lock() {
            for key in cfg.displays.keys() {
                let display_id = DisplayId(key.clone());
                journal.entry(display_id.clone()).or_insert_with(|| {
                    VecDeque::from([ScreensaverItemReport {
                        display_id,
                        uri: None,
                        luma: None,
                        observed_at,
                    }])
                });
            }
        }
    }
    tokio::spawn(run(deps))
}

/// Tri-state park/run bookkeeping for the `wear_tracker_started` /
/// `_parked` / `_resumed` log-event literals: `None` until the first tick,
/// then tracks the last-observed `[wear].enabled` value.
type EnabledHistory = Option<bool>;

#[allow(clippy::too_many_lines)]
async fn run(mut deps: WearTrackerDeps) {
    let mut state = TrackerState::default();
    let mut was_enabled: EnabledHistory = None;
    // #47 fix: NOT `dormant_core::paths::wear_state_dir()` — see
    // `WearTrackerDeps::dir`'s doc comment. `deps.dir` was resolved
    // synchronously by the caller before this task was ever spawned.
    let dir = deps.dir.clone();

    // Issue #94 follow-up: sweep orphaned persist tmp files once at startup,
    // before any ledger in this run is ever loaded/persisted — see
    // `prune_stale_wear_temps`'s doc comment for why this is needed now that
    // `persist_ledger` writes a unique tmp name per call.
    prune_stale_wear_temps(&dir);

    let mut interval = new_interval(deps.config_rx.borrow().wear.sample_interval);

    loop {
        tokio::select! {
            () = deps.cancel.cancelled() => {
                // Final persist on daemon shutdown (spec §2/§4.2: "on
                // daemon shutdown AND on park") — flush every currently-
                // loaded, non-readonly ledger before the task stops. In-
                // memory wear that has accumulated since the last
                // `persist_interval` boundary would otherwise be silently
                // lost on every daemon restart (T7 review M3).
                persist_all_dirty(&state, &dir);
                break;
            }
            changed = deps.config_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                let period = deps.config_rx.borrow().wear.sample_interval;
                interval = new_interval(period);
            }
            _ = interval.tick() => {
                let boundary = Tick::now();
                let cfg = deps.config_rx.borrow().clone();

                if !cfg.wear.enabled {
                    if was_enabled != Some(false) {
                        // Park EDGE: flush accumulated wear before parking
                        // — spec §2: "Flipping false parks it after a
                        // final persist" (T7 review M3).
                        persist_all_dirty(&state, &dir);
                        tracing::info!(event = "wear_tracker_parked");
                    }
                    was_enabled = Some(false);
                    continue;
                }
                match was_enabled {
                    None => tracing::info!(event = "wear_tracker_started"),
                    Some(false) => tracing::info!(event = "wear_tracker_resumed"),
                    Some(true) => {}
                }
                was_enabled = Some(true);

                let executors = deps.executors_rx.borrow().clone();
                let Some(snapshot) = request_snapshot(&deps.ctl_tx).await else {
                    continue;
                };

                let now = now_epoch_s();
                ensure_ledgers_loaded(&mut state, &cfg, &executors, &dir, now, &deps.observations);

                // Compute the wall-clock-INDEPENDENT elapsed span since the
                // previous attribution tick (issue #210 / sweep-2 Task 15).
                // First call after a fresh `TrackerState` falls back to the
                // configured sample interval; subsequent calls saturate the
                // raw `Instant` delta at 2× sample interval so a
                // suspend-resume cannot attribute hours of phantom on-time.
                // The shell owns this because `tick` must stay pure.
                let max_span = cfg.wear.sample_interval.saturating_mul(2);
                let monotonic_span = state
                    .last_tick_at
                    .map_or(cfg.wear.sample_interval, |prev| {
                        boundary.0.saturating_duration_since(prev).min(max_span)
                    });
                state.last_tick_at = Some(boundary.0);

                let samples = collect_samples(&snapshot, &executors, &cfg.wear).await;
                let latest_grids = deps
                    .latest_grids
                    .read()
                    .map_or_else(|_| HashMap::new(), |grids| grids.clone());
                let sampler_statuses = deps
                    .sampler_statuses
                    .read()
                    .map_or_else(|_| std::collections::BTreeMap::new(), |statuses| statuses.clone());
                let mut injected_grids = HashMap::new();
                let mut sample_fallbacks = HashMap::new();
                for display in cfg.wear.active_sampling.selected_displays() {
                    let display = DisplayId(display);
                    let (sample, fallback) = filter_sample_for_tick(
                        latest_grids.get(&display),
                        boundary,
                        cfg.wear.sample_interval.saturating_mul(2),
                    );
                    if let Some(sample) = sample {
                        injected_grids.insert(display.clone(), sample.clone());
                    }
                    if let Some(fallback) = sampler_status_fallback(sampler_statuses.get(&display))
                        .or(fallback)
                    {
                        sample_fallbacks.insert(display, fallback);
                    }
                }

                #[cfg(feature = "render")]
                let exposures = collect_exposure_slices(
                    &deps.item_journal,
                    &mut state,
                    Tick::now().0,
                    &cfg.wear,
                );
                #[cfg(not(feature = "render"))]
                let exposures = HashMap::new();

                let actions = tick_with_grids(
                    &mut state,
                    &snapshot,
                    &samples,
                    &cfg.wear,
                    now,
                    monotonic_span,
                    &injected_grids,
                    &sample_fallbacks,
                    &exposures,
                );
                apply_actions(&mut state, actions, &executors, &deps.ctl_tx, &dir).await;
                sync_handle(&state, &deps.handle);
                #[cfg(feature = "render")]
                sync_heat_snapshots(&state, &deps.heat_snapshots);
            }
        }
    }
}

fn new_interval(period: Duration) -> tokio::time::Interval {
    let mut interval = tokio::time::interval(period.max(Duration::from_millis(1)));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    interval
}

fn now_epoch_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Request a point-in-time [`StateSnapshot`] from the current generation's
/// engine. `None` on a transient miss (no live generation, or the reply
/// raced a reload swap) — the caller simply skips that tick.
async fn request_snapshot(ctl: &mpsc::Sender<ControlMsg>) -> Option<StateSnapshot> {
    let (tx, rx) = oneshot::channel();
    if ctl.send(ControlMsg::Snapshot(tx)).await.is_err() {
        return None;
    }
    tokio::time::timeout(Duration::from_secs(2), rx)
        .await
        .ok()?
        .ok()
}

/// For every display the current generation exposes, resolve its on-disk
/// ledger status exactly once (load / corrupt-recover / future-version /
/// brand-new) and insert the result into `state`.
fn ensure_ledgers_loaded(
    state: &mut TrackerState,
    cfg: &Config,
    executors: &HashMap<DisplayId, Arc<dyn CommandSink>>,
    dir: &Path,
    now_epoch_s: u64,
    observations: &ObservationHub,
) {
    for display_id in executors.keys() {
        if state.resolved.contains(display_id) {
            continue;
        }
        state.resolved.insert(display_id.clone());

        let display_cfg = cfg.displays.get(&display_id.0);
        let panel_type = display_cfg.map(|d| d.panel_type).unwrap_or_default();
        let native_max = display_cfg.map_or(NATIVE_MAX_DEFAULT, |d| native_max_for(&d.controllers));
        state.native_max.insert(display_id.clone(), native_max);

        // Panel identity (spec §3 / T7 review M1): prefer the controller
        // chain's own panel-derived identity over the config display name,
        // so a `[displays.*]` rename never orphans an existing ledger.
        // Only controllers with no readback (`command`, `kwin-dpms`,
        // `ha-passthrough`) fall back to the config key as their identity source.
        let identity_source = executors
            .get(display_id)
            .and_then(|sink| sink.wear_identity())
            .unwrap_or_else(|| display_id.0.clone());
        let legacy_key = sanitize_identity_key(&identity_source);
        let key = ledger_identity_key(&identity_source);
        state.storage_key.insert(display_id.clone(), key.clone());

        let identity = WearIdentity {
            key: key.clone(),
            display_name: display_id.0.clone(),
            config_display_id: Some(display_id.0.clone()),
        };
        let mut result = load_or_create_ledger(
            dir,
            &key,
            &legacy_key,
            identity,
            panel_type,
            cfg.wear.grid_rows,
            cfg.wear.grid_cols,
            now_epoch_s,
            observations,
        );
        if let Some(sink) = executors.get(display_id)
            && sink.claim_identity().as_deref() == Some(identity_source.as_str())
            && identity_source.split(':').count() == 3
            && !result.persist_readonly
        {
            let mut sources = vec![display_id.0.clone()];
            if let Some(bus) = sink.panel_identity() {
                sources.insert(0, bus);
            }
            adopt_panel_ledgers(dir, &key, &sources, &mut result);
        }
        state.ledgers.insert(display_id.clone(), result.ledger);
        if result.needs_seed {
            state.pending_seed.insert(display_id.clone());
        }
        if result.persist_readonly {
            state.persist_readonly.insert(display_id.clone());
        }
    }

    // Refresh panel_type from config for already-resolved displays (reload /
    // mid-run config-edit path). panel_type is config-declared, never
    // auto-detected — a persisted ledger created before the operator set the
    // field must adopt the config's current value, and a reload that swaps in
    // a new generation with a different panel_type must propagate to the
    // in-memory ledger immediately.
    {
        let resolved: Vec<DisplayId> = state.resolved.iter().cloned().collect();
        for display_id in &resolved {
            let display_cfg = cfg.displays.get(&display_id.0);
            let cfg_panel_type = display_cfg.map(|d| d.panel_type).unwrap_or_default();
            if let Some(ledger) = state.ledgers.get_mut(display_id)
                && ledger.panel_type != cfg_panel_type
            {
                tracing::debug!(
                    event = "wear_panel_type_updated",
                    display = %display_id,
                    from = ?ledger.panel_type,
                    to = ?cfg_panel_type,
                );
                ledger.panel_type = cfg_panel_type;
                // Reset the persist clock so the persist-interval check
                // emits a Persist action on this same loop iteration
                // (ensure_ledgers_loaded runs before tick()) and writes the
                // updated panel_type to disk before the next restart.
                state.last_persist_epoch_s.insert(display_id.clone(), 0);
            }
        }
    }
}

/// Persist every currently-loaded, non-readonly ledger — the "final
/// persist" spec §2/§4.2 requires on daemon shutdown AND on the
/// enabled→disabled park edge (T7 review M3). Read-only ledgers (future
/// schema version, or a corrupt-rename that itself failed) are skipped,
/// same as the periodic `Persist` action's guard in `apply_actions`.
fn persist_all_dirty(state: &TrackerState, dir: &Path) {
    for (display_id, ledger) in &state.ledgers {
        if state.persist_readonly.contains(display_id) {
            continue;
        }
        let key = state
            .storage_key
            .get(display_id)
            .cloned()
            .unwrap_or_else(|| ledger_identity_key(&display_id.0));
        if let Err(e) = persist_ledger(dir, &key, ledger) {
            tracing::warn!(event = "wear_persist_failed", display = %display_id, error = %e);
        }
    }
}

/// ASYNC SHELL: sample panel state (sampler priority, bounded by
/// `cfg.read_timeout`) only for displays currently in the `active` OR
/// `grace` phase (both map to `stage_literal`'s `"active"` — spec §4.2's
/// attribution table pins them to the same row) — every other stage uses a
/// fixed attribution factor and needs no hardware read.
async fn collect_samples(
    snapshot: &StateSnapshot,
    executors: &HashMap<DisplayId, Arc<dyn CommandSink>>,
    cfg: &WearConfig,
) -> HashMap<DisplayId, Option<PanelState>> {
    let mut out = HashMap::new();
    for (id_str, dsnap) in &snapshot.displays {
        let display_id = DisplayId(id_str.clone());
        let Some(sink) = executors.get(&display_id) else {
            continue;
        };
        let stage_kind = stage_literal(&dsnap.phase, dsnap.stage.as_ref());
        let sample = if stage_kind == "active" {
            tokio::time::timeout(cfg.read_timeout, sink.read_state_sampled())
                .await
                .unwrap_or(None)
        } else {
            None
        };
        out.insert(display_id, sample);
    }
    out
}

/// Apply the actions a `tick` call returned: file I/O, event-bus publish,
/// and the one-shot usage-hours seed read.
async fn apply_actions(
    state: &mut TrackerState,
    actions: Vec<TrackerAction>,
    executors: &HashMap<DisplayId, Arc<dyn CommandSink>>,
    ctl_tx: &mpsc::Sender<ControlMsg>,
    dir: &Path,
) {
    for action in actions {
        match action {
            TrackerAction::SampledSelection { display, sample } => {
                // Selection is intentionally I/O-free; Task 13 consumes its grid.
                drop((display, sample));
            }
            TrackerAction::UniformSelection {
                display: display_id,
                fallback,
            } => {
                // A follow-up consumer will use this tag for spatial-fallback
                // attribution; until then, log the reason literal so a gated
                // stream is observable in the daemon log.
                if let Some(tag) = fallback {
                    tracing::debug!(
                        event = "wear_uniform_selection",
                        display = %display_id,
                        reason = tag.as_str(),
                    );
                }
            }
            TrackerAction::Attribute { .. } => {
                // Already applied to the ledger inside `tick`; nothing left
                // for the shell to do beyond the `sync_handle` pass below.
            }
            TrackerAction::Persist {
                display: display_id,
            } => {
                if state.persist_readonly.contains(&display_id) {
                    continue;
                }
                let Some(ledger) = state.ledgers.get(&display_id) else {
                    continue;
                };
                // Use the SAME resolved storage key `ensure_ledgers_loaded`
                // used to load this ledger (T7 review M1) — recomputing
                // from `display_id.0` here would silently diverge from the
                // file this ledger was actually loaded from whenever
                // `wear_identity()` won over the config key.
                let key = state
                    .storage_key
                    .get(&display_id)
                    .cloned()
                    .unwrap_or_else(|| ledger_identity_key(&display_id.0));
                if let Err(e) = persist_ledger(dir, &key, ledger) {
                    tracing::warn!(event = "wear_persist_failed", display = %display_id, error = %e);
                }
            }
            TrackerAction::EmitSnapshot {
                display,
                total_on_hours,
                sample_count,
                attribution_mode,
            } => {
                let _ = ctl_tx
                    .send(ControlMsg::PublishDaemonEvent(DaemonEvent::WearSnapshot {
                        display,
                        total_on_hours,
                        sample_count,
                        wear_attribution_mode: attribution_mode,
                    }))
                    .await;
            }
            TrackerAction::EmitAdvisory {
                display,
                hours_since_long_dwell,
            } => {
                let _ = ctl_tx
                    .send(ControlMsg::PublishDaemonEvent(
                        DaemonEvent::CompensationAdvisory {
                            display,
                            hours_since_long_dwell,
                        },
                    ))
                    .await;
            }
            TrackerAction::Seed {
                display: display_id,
            } => {
                let Some(sink) = executors.get(&display_id) else {
                    continue;
                };
                if let Some(hours) = sink.read_usage_hours().await {
                    if let Some(ledger) = state.ledgers.get_mut(&display_id) {
                        ledger.seeded_usage_hours = Some(hours);
                    }
                    tracing::info!(event = "wear_ledger_seeded", display = %display_id, hours);
                }
            }
        }
    }
}

/// Copy every ledger in `state` into the shared [`WearHandle`] so concurrent
/// readers (IPC/WebUI) see the latest attribution. Keyed by the same
/// resolved `storage_key` used for the ledger filename (T7 review M1) — NOT
/// recomputed from the config display id, which would silently diverge from
/// the filename whenever `wear_identity()` won.
fn sync_handle(state: &TrackerState, handle: &WearHandle) {
    let Ok(mut guard) = handle.write() else {
        return;
    };
    for (display_id, ledger) in &state.ledgers {
        let key = state
            .storage_key
            .get(display_id)
            .cloned()
            .unwrap_or_else(|| ledger_identity_key(&display_id.0));
        guard.insert(key, ledger.clone());
    }
}

#[cfg(feature = "render")]
fn sync_heat_snapshots(state: &TrackerState, handle: &dormant_render::HeatSnapshotHandle) {
    let Ok(mut snapshots) = handle.write() else {
        return;
    };
    snapshots.clear();
    for (display_id, ledger) in &state.ledgers {
        let Some(config_id) = ledger.identity.config_display_id.as_ref() else {
            continue;
        };
        let Some(heat) = dormant_core::spatial_grid::HeatGrid::new(
            ledger.grid_rows,
            ledger.grid_cols,
            ledger.heat_map(),
        ) else {
            tracing::warn!(
                event = "wear_heat_snapshot_invalid",
                display = %display_id,
                config_display_id = %config_id,
            );
            continue;
        };
        snapshots.insert(dormant_core::types::DisplayId(config_id.clone()), heat);
    }
}

#[cfg(feature = "render")]
/// Split ordered render reports into contiguous intervals within one
/// monotonic attribution window. The caller supplies the retained report from
/// the previous drain as part of `reports`; no journal or tracker state is
/// consulted here.
fn split_exposure_slices(
    reports: &[ScreensaverItemReport],
    start: Instant,
    boundary: Instant,
) -> Option<Vec<ScreensaverExposureSlice>> {
    let mut current = reports.iter().rfind(|report| report.observed_at <= start)?;
    let mut cursor = start;
    let mut slices = Vec::new();
    for report in reports.iter().filter(|report| report.observed_at > start) {
        let at = report.observed_at.min(boundary);
        if at > cursor {
            slices.push(ScreensaverExposureSlice {
                span: at.duration_since(cursor),
                luma: exposure_luma(current),
            });
        }
        current = report;
        cursor = at;
    }
    if cursor < boundary {
        slices.push(ScreensaverExposureSlice {
            span: boundary.duration_since(cursor),
            luma: exposure_luma(current),
        });
    }
    Some(slices)
}

#[cfg(feature = "render")]
fn exposure_luma(report: &ScreensaverItemReport) -> ScreensaverExposureLuma {
    if report.uri.is_none() {
        ScreensaverExposureLuma::NoItem
    } else {
        ScreensaverExposureLuma::Item(report.luma.clone())
    }
}

#[cfg(feature = "render")]
/// Drain render reports through the current monotonic tick boundary and turn
/// them into exact, contiguous exposure slices. A missing report at the window
/// start means the bounded journal can have incomplete history. Use the
/// missing-history marker so `tick` applies the uniform fallback.
fn collect_exposure_slices(
    journal: &crate::app::CurrentItemJournal,
    state: &mut TrackerState,
    boundary: Instant,
    cfg: &WearConfig,
) -> HashMap<DisplayId, Vec<ScreensaverExposureSlice>> {
    let sample_interval_s = cfg.sample_interval.as_secs().max(1);
    let max_span_s = sample_interval_s.saturating_mul(2);
    let default_span = Duration::from_secs(sample_interval_s);
    let elapsed = state.screensaver_tick_at.map_or(default_span, |previous| {
        boundary
            .checked_duration_since(previous)
            .unwrap_or_default()
    });
    let span = elapsed.min(Duration::from_secs(max_span_s));
    let start = boundary.checked_sub(span).unwrap_or(boundary);
    state.screensaver_tick_at = Some(boundary);
    let mut output = HashMap::new();

    for display_id in state.ledgers.keys() {
        let mut reports = Vec::new();
        let Ok(mut guard) = journal.lock() else {
            tracing::warn!(event = "screensaver_item_journal_unavailable");
            output.insert(
                display_id.clone(),
                vec![ScreensaverExposureSlice {
                    span,
                    luma: ScreensaverExposureLuma::MissingHistory,
                }],
            );
            continue;
        };
        if let Some(queue) = guard.get_mut(display_id) {
            let mut retained = VecDeque::new();
            while let Some(report) = queue.pop_front() {
                if report.observed_at <= boundary {
                    reports.push(report);
                } else {
                    retained.push_back(report);
                }
            }
            // Keep the baseline in the bounded journal so overflow can remove it.
            if let Some(latest) = reports.iter().max_by_key(|report| report.observed_at) {
                retained.push_front(latest.clone());
            }
            *queue = retained;
        }
        drop(guard);

        reports.sort_by_key(|report| report.observed_at);
        let slices = split_exposure_slices(&reports, start, boundary).unwrap_or_else(|| {
            vec![ScreensaverExposureSlice {
                span,
                luma: ScreensaverExposureLuma::MissingHistory,
            }]
        });
        output.insert(display_id.clone(), slices);
    }

    output
}

// ── Pure core ────────────────────────────────────────────────────────────────

/// In-memory tracker bookkeeping, carried across ticks. Contains no shared
/// (`Arc`/lock) state — the async shell owns one `TrackerState` and
/// periodically syncs its ledgers into the shared [`WearHandle`].
#[derive(Default)]
struct TrackerState {
    ledgers: HashMap<DisplayId, WearLedger>,
    /// Displays whose on-disk status has already been resolved (loaded,
    /// recovered, or confirmed absent) — the shell only touches the
    /// filesystem once per display.
    resolved: HashSet<DisplayId>,
    /// Freshly created (no prior file) ledgers awaiting a one-shot
    /// `read_usage_hours()` seed.
    pending_seed: HashSet<DisplayId>,
    /// Displays whose on-disk ledger is a newer schema version than this
    /// build understands — never persist over that file.
    persist_readonly: HashSet<DisplayId>,
    /// In-memory advisory latch (NOT persisted): true once an advisory has
    /// fired for the current baseline/observed window, cleared on the next
    /// qualifying long dwell.
    advisory_active: HashMap<DisplayId, bool>,
    /// Epoch-seconds the display's current dark span started, if any.
    dwell_start: HashMap<DisplayId, Option<u64>>,
    /// Epoch-seconds of the last successful persist, per display.
    last_persist_epoch_s: HashMap<DisplayId, u64>,
    /// Monotonic boundary of the previous attribution tick. Drives the
    /// non-screensaver wear span so a backward wall-clock step (NTP
    /// correction, suspend-resume) cannot zero or corrupt attributed
    /// wear — `last_sample_at_epoch_s` is kept only for storage/persist
    /// and advisory math, never as a span source.
    last_tick_at: Option<Instant>,
    /// Resolved on-disk storage key per display (T7 review M1):
    /// `CommandSink::wear_identity()` when available, else the encoded
    /// config key. Used consistently for the ledger filename,
    /// `WearIdentity.key`, and the `WearHandle` map key so a config rename
    /// cannot orphan an already-tracked panel's ledger.
    storage_key: HashMap<DisplayId, String>,
    /// Per-display native brightness top-of-scale (T7 review M2): 50 for a
    /// `samsung-tizen`-controlled display, 100 (DDC/CI `0x10` scale)
    /// otherwise. Populated once per display in `ensure_ledgers_loaded`.
    native_max: HashMap<DisplayId, u16>,
    /// True while the `"active"`/`"grace"` phase is currently degrading to
    /// `fallback_brightness` because no real sample was available; cleared
    /// the instant a real sample succeeds. Gates `wear_sample_fallback` to
    /// log once per fallback EPISODE rather than once per tick (T7 review
    /// S2 — spec §4.3.3's rate-limit note).
    sample_fallback_active: HashMap<DisplayId, bool>,
    /// Monotonic boundary of the previous screensaver attribution tick.
    #[cfg(feature = "render")]
    screensaver_tick_at: Option<Instant>,
    /// True while screensaver attribution is using a tagged uniform fallback.
    screensaver_fallback_active: HashMap<DisplayId, bool>,
    /// True while sampled attribution is using a tagged uniform fallback.
    sampled_attribution_fallback_active: HashMap<DisplayId, bool>,
}

/// One contiguous screensaver exposure interval within a tracker window.
#[derive(Debug, Clone, PartialEq)]
struct ScreensaverExposureSlice {
    span: Duration,
    luma: ScreensaverExposureLuma,
}

#[derive(Debug, Clone, PartialEq)]
enum ScreensaverExposureLuma {
    #[cfg(feature = "render")]
    NoItem,
    MissingHistory,
    #[cfg(any(feature = "render", test))]
    Item(Option<LumaGrid>),
}

/// One action the pure [`tick`] wants the async shell to perform.
#[derive(Debug, Clone, PartialEq)]
enum TrackerAction {
    /// A fresh active-time grid survived shell filtering and phase re-check.
    /// Task 13 turns this selection into spatial ledger attribution.
    SampledSelection {
        display: DisplayId,
        sample: SampledGrid,
    },
    /// No fresh grid is available for an active-time attribution window.
    UniformSelection {
        display: DisplayId,
        fallback: Option<SampleFallbackTag>,
    },
    /// Attribution was applied to `display`'s ledger (informational — the
    /// mutation already happened inside `tick`; shell/tests use this to
    /// observe what happened).
    Attribute {
        display: DisplayId,
        span: Duration,
        norm: f64,
        mode: WearAttributionMode,
    },
    /// Persist `display`'s ledger to disk now.
    Persist { display: DisplayId },
    /// Publish a `WearSnapshot` event for `display`.
    EmitSnapshot {
        display: DisplayId,
        total_on_hours: f64,
        sample_count: u64,
        attribution_mode: WearAttributionMode,
    },
    /// Publish a `CompensationAdvisory` event for `display`.
    EmitAdvisory {
        display: DisplayId,
        hours_since_long_dwell: u64,
    },
    /// Seed `display`'s freshly created ledger with `read_usage_hours()`.
    Seed { display: DisplayId },
}

/// Reason a sample was filtered before entering pure tracker logic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleFallbackTag {
    /// The sampler has not published a grid for this tick.
    Missing,
    /// The newest published grid exceeds the monotonic freshness bound.
    Stale,
    /// Sampling is suspended and has tagged uniform attribution explicitly.
    Suspended,
    /// The source gate reports a different input than the expected source
    /// (e.g. the TV is on Netflix, not our HDMI). The panel is still ON and
    /// aging, so attribution degrades to uniform tagged `source_mismatch` —
    /// never suspended, never a zero span; only spatial attribution is
    /// suppressed.
    SourceMismatch,
    /// The source gate could not establish the active input safely. Like
    /// [`SourceMismatch`](Self::SourceMismatch), the panel keeps aging and
    /// attribution degrades to uniform tagged `source_unknown`.
    SourceUnknown,
}

impl SampleFallbackTag {
    /// Stable wire/log literal for this fallback reason. The source-gate
    /// literals mirror `active_sampler::sampling_uniform_reason` so a grep
    /// for `source_mismatch` / `source_unknown` spans both modules.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Stale => "stale",
            Self::Suspended => "suspended",
            Self::SourceMismatch => "source_mismatch",
            Self::SourceUnknown => "source_unknown",
        }
    }
}

/// Phase-safe source selection for active and grace windows.
enum AttributionSelection<'a> {
    Sampled(&'a SampledGrid),
    Uniform(Option<SampleFallbackTag>),
}

/// Keep capture-age arithmetic at the shell boundary with its monotonic tick.
fn filter_sample_for_tick(
    sample: Option<&SampledGrid>,
    boundary: Tick,
    max_age: Duration,
) -> (Option<&SampledGrid>, Option<SampleFallbackTag>) {
    let Some(sample) = sample else {
        return (None, Some(SampleFallbackTag::Missing));
    };
    let age = boundary.0.saturating_duration_since(sample.captured_at.0);
    if age <= max_age {
        (Some(sample), None)
    } else {
        (None, Some(SampleFallbackTag::Stale))
    }
}

fn sampler_status_fallback(
    status: Option<&crate::active_sampler::SamplerStatus>,
) -> Option<SampleFallbackTag> {
    let status = status?;
    // Source-gate reasons outrank Missing/Stale/Suspended: a gated stream
    // (TV on Netflix instead of our HDMI) still ages the panel, so the tick
    // degrades to uniform attribution tagged with the gate reason — never
    // suspended, never a zero span. The literals mirror
    // `active_sampler::sampling_uniform_reason` (`source_mismatch` /
    // `source_unknown`); `Matched` and an unconfigured gate (`None`) fall
    // through to the suspended check.
    let gate_tag = match status.source_gate.as_ref() {
        Some(crate::active_sampler::source_gate::SourceGate::Mismatched { .. }) => {
            Some(SampleFallbackTag::SourceMismatch)
        }
        Some(crate::active_sampler::source_gate::SourceGate::Unknown { .. }) => {
            Some(SampleFallbackTag::SourceUnknown)
        }
        Some(crate::active_sampler::source_gate::SourceGate::Matched) | None => None,
    };
    gate_tag.or_else(|| {
        (status.uniform_reason == Some(crate::active_sampler::WEAR_SAMPLING_SUSPENDED))
            .then_some(SampleFallbackTag::Suspended)
    })
}

/// A captured frame is valid only while the current state still permits it.
fn select_sample_for_attribution<'a>(
    phase: &str,
    stage: Option<&StageInfo>,
    sampled: Option<&'a SampledGrid>,
    fallback: Option<SampleFallbackTag>,
) -> AttributionSelection<'a> {
    if stage.is_none() && matches!(phase, "active" | "grace") {
        sampled.map_or(
            AttributionSelection::Uniform(fallback),
            AttributionSelection::Sampled,
        )
    } else {
        AttributionSelection::Uniform(None)
    }
}

/// Classify a display's effective wear-attribution stage from its
/// [`StateSnapshot`] phase + active ladder stage.
fn stage_literal(phase: &str, stage: Option<&StageInfo>) -> &'static str {
    if let Some(s) = stage {
        return match s.kind {
            StageKind::RenderScreensaver => "render_screensaver",
            StageKind::RenderBlack => "render_black",
            StageKind::Controller(_) => "blanked",
        };
    }
    match phase {
        // Spec §4.2's attribution table pins "active OR grace" to the same
        // row (brightness via read_state(), fallback on a miss) — grace is
        // the display-still-fully-on countdown window before every blank,
        // not an unenumerated phase (T7 review M4).
        "active" | "grace" => "active",
        "blanked" => "blanked",
        _ => "unknown",
    }
}

fn screensaver_uniform_fallback(
    latches: &mut HashMap<DisplayId, bool>,
    display_id: &DisplayId,
    span: Duration,
    norm: f64,
    reason: &'static str,
    actions: &mut Vec<TrackerAction>,
    ledger: &mut WearLedger,
) {
    let already_active = latches.get(display_id).copied().unwrap_or(false);
    if !already_active {
        tracing::warn!(
            event = "wear_screensaver_luma_fallback",
            display = %display_id,
            reason = reason
        );
    }
    latches.insert(display_id.clone(), true);
    attribute_screensaver_uniform_span(display_id, span, norm, actions, ledger);
}

fn attribute_screensaver_uniform_span(
    display_id: &DisplayId,
    span: Duration,
    norm: f64,
    actions: &mut Vec<TrackerAction>,
    ledger: &mut WearLedger,
) {
    ledger.attribute_uniform(span, norm);
    actions.push(TrackerAction::Attribute {
        display: display_id.clone(),
        span,
        norm,
        mode: WearAttributionMode::Uniform,
    });
}

fn sampled_uniform_fallback(
    latches: &mut HashMap<DisplayId, bool>,
    display_id: &DisplayId,
    span: Duration,
    norm: f64,
    actions: &mut Vec<TrackerAction>,
    ledger: &mut WearLedger,
) {
    let already_active = latches.get(display_id).copied().unwrap_or(false);
    if !already_active {
        tracing::warn!(
            event = "wear_sampled_luma_fallback",
            display = %display_id,
            reason = "ledger_grid_mismatch",
            ledger_grid_rows = ledger.grid_rows,
            ledger_grid_cols = ledger.grid_cols,
        );
    }
    latches.insert(display_id.clone(), true);
    ledger.attribute_uniform(span, norm);
    actions.push(TrackerAction::Attribute {
        display: display_id.clone(),
        span,
        norm,
        mode: WearAttributionMode::Uniform,
    });
}

/// Pure tracker tick: given the current snapshot/samples/config, mutate
/// `state`'s ledgers and bookkeeping in place and return the actions the
/// shell must execute. Zero I/O, zero tokio — see module docs.
///
/// `monotonic_span` is the wall-clock-INDEPENDENT elapsed time since the
/// previous tick — the shell computes it from `state.last_tick_at` against
/// a monotonic `Instant` (issue #210 / sweep-2 Task 15). Non-screensaver
/// attribution rows use it as their span source; the screensaver path
/// keeps its own per-item exposure slices which are already in the
/// monotonic domain. `now_epoch_s` is retained solely for the persisted
/// `last_sample_at_epoch_s` field, dwell tracking, and the advisory math.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn tick_with_grids(
    state: &mut TrackerState,
    snapshot: &StateSnapshot,
    samples: &HashMap<DisplayId, Option<PanelState>>,
    cfg: &WearConfig,
    now_epoch_s: u64,
    monotonic_span: Duration,
    injected_grids: &HashMap<DisplayId, SampledGrid>,
    fallbacks: &HashMap<DisplayId, SampleFallbackTag>,
    exposures: &HashMap<DisplayId, Vec<ScreensaverExposureSlice>>,
) -> Vec<TrackerAction> {
    let mut actions = Vec::new();
    if !cfg.enabled {
        return actions;
    }

    let max_span = cfg.sample_interval.saturating_mul(2);
    // Defensive clamp — the shell already bounds `monotonic_span` against
    // 2× sample interval, but a stray caller (test, future scheduler
    // change) must never be able to attribute hours of phantom on-time
    // after a suspend-resume.
    let monotonic_span = monotonic_span.min(max_span);
    let persist_interval_s = cfg.persist_interval.as_secs().max(1);
    let short_cycle_s = cfg.short_cycle_dwell.as_secs();
    let sampled_displays = cfg.active_sampling.selected_displays();

    for (id_str, dsnap) in &snapshot.displays {
        let display_id = DisplayId(id_str.clone());
        let Some(ledger) = state.ledgers.get_mut(&display_id) else {
            continue;
        };
        let fallback_latches = &mut state.screensaver_fallback_active;
        let sampled_fallback_latches = &mut state.sampled_attribution_fallback_active;

        // Grid resize on config change.
        if ledger.grid_rows != cfg.grid_rows || ledger.grid_cols != cfg.grid_cols {
            ledger.resize_grid(cfg.grid_rows, cfg.grid_cols);
        }

        // Seed (once) — the shell populated `pending_seed` when it created
        // this ledger fresh (no prior file on disk).
        if state.pending_seed.remove(&display_id) {
            actions.push(TrackerAction::Seed {
                display: display_id.clone(),
            });
        }

        let stage_kind = stage_literal(&dsnap.phase, dsnap.stage.as_ref());
        let mut sampled_grid = None;
        let mut attribution_mode = WearAttributionMode::Uniform;

        // ── Attribution ──────────────────────────────────────────────────
        // The screensaver path already lives in the monotonic domain
        // (per-item `ScreensaverExposureSlice.span` sums). Every OTHER
        // stage — active, grace, blanked, render_black — uses the
        // shell-supplied `monotonic_span`, so a backward wall-clock step
        // cannot zero or corrupt attributed wear (issue #210).
        let span = if stage_kind == "render_screensaver" {
            exposures.get(&display_id).map_or(monotonic_span, |slices| {
                slices.iter().map(|slice| slice.span).sum()
            })
        } else {
            monotonic_span
        };

        let norm = match stage_kind {
            "render_screensaver" => cfg.screensaver_factor.clamp(0.0, 1.0),
            "render_black" | "blanked" => 0.0,
            "active" => {
                if cfg.active_sampling.enabled
                    && sampled_displays
                        .iter()
                        .any(|display| display == &display_id.0)
                {
                    let selection = select_sample_for_attribution(
                        &dsnap.phase,
                        dsnap.stage.as_ref(),
                        injected_grids.get(&display_id),
                        fallbacks.get(&display_id).copied(),
                    );
                    match selection {
                        AttributionSelection::Sampled(sample) => {
                            actions.push(TrackerAction::SampledSelection {
                                display: display_id.clone(),
                                sample: sample.clone(),
                            });
                            sampled_grid = Some(sample.grid.clone());
                        }
                        AttributionSelection::Uniform(fallback) => {
                            actions.push(TrackerAction::UniformSelection {
                                display: display_id.clone(),
                                fallback,
                            });
                        }
                    }
                }
                let sample = samples.get(&display_id).cloned().flatten();
                // T7 review S2: log `wear_sample_fallback` once per
                // fallback EPISODE (spec §4.3.3's rate-limit note), not
                // once per tick — reset the latch the moment a real
                // sample succeeds again.
                if sample.is_none() {
                    let already_fallback = state
                        .sample_fallback_active
                        .get(&display_id)
                        .copied()
                        .unwrap_or(false);
                    if !already_fallback {
                        tracing::debug!(event = "wear_sample_fallback", display = %display_id);
                    }
                    state
                        .sample_fallback_active
                        .insert(display_id.clone(), true);
                } else {
                    state
                        .sample_fallback_active
                        .insert(display_id.clone(), false);
                }
                // T7 review M2: per-display native scale (Samsung port-1516
                // reports 0..=50; DDC/CI 0x10 reports 0..=100).
                let native_max = state
                    .native_max
                    .get(&display_id)
                    .copied()
                    .unwrap_or(NATIVE_MAX_DEFAULT);
                brightness_norm(
                    &sample.unwrap_or_default(),
                    native_max,
                    cfg.fallback_brightness,
                )
            }
            _ => cfg.fallback_brightness.clamp(0.0, 1.0),
        };

        if stage_kind == "render_screensaver" {
            let missing_history = [ScreensaverExposureSlice {
                span,
                luma: ScreensaverExposureLuma::MissingHistory,
            }];
            let slices = exposures
                .get(&display_id)
                .map_or(&missing_history[..], Vec::as_slice);
            if slices.is_empty() || slices.iter().map(|slice| slice.span).sum::<Duration>() != span
            {
                screensaver_uniform_fallback(
                    fallback_latches,
                    &display_id,
                    span,
                    norm,
                    "invalid_exposure_slices",
                    &mut actions,
                    ledger,
                );
            } else {
                for slice in slices {
                    let luma = match &slice.luma {
                        #[cfg(feature = "render")]
                        ScreensaverExposureLuma::NoItem => {
                            fallback_latches.insert(display_id.clone(), false);
                            attribute_screensaver_uniform_span(
                                &display_id,
                                slice.span,
                                norm,
                                &mut actions,
                                ledger,
                            );
                            continue;
                        }
                        #[cfg(any(feature = "render", test))]
                        ScreensaverExposureLuma::Item(Some(luma)) => Ok(luma),
                        #[cfg(any(feature = "render", test))]
                        ScreensaverExposureLuma::Item(None) => Err("luma_unavailable"),
                        ScreensaverExposureLuma::MissingHistory => Err("item_journal_incomplete"),
                    };
                    let luma: &LumaGrid = match luma {
                        Ok(luma) => luma,
                        Err(reason) => {
                            screensaver_uniform_fallback(
                                fallback_latches,
                                &display_id,
                                slice.span,
                                norm,
                                reason,
                                &mut actions,
                                ledger,
                            );
                            continue;
                        }
                    };
                    let Some(cells) = resample_area(
                        &luma.cells,
                        LUMA_GRID_ROWS,
                        LUMA_GRID_COLS,
                        ledger.grid_rows,
                        ledger.grid_cols,
                    ) else {
                        screensaver_uniform_fallback(
                            fallback_latches,
                            &display_id,
                            slice.span,
                            norm,
                            "luma_invalid",
                            &mut actions,
                            ledger,
                        );
                        continue;
                    };
                    if ledger.attribute_spatial(slice.span, norm, &cells).is_err() {
                        screensaver_uniform_fallback(
                            fallback_latches,
                            &display_id,
                            slice.span,
                            norm,
                            "ledger_grid_mismatch",
                            &mut actions,
                            ledger,
                        );
                        continue;
                    }
                    fallback_latches.insert(display_id.clone(), false);
                    actions.push(TrackerAction::Attribute {
                        display: display_id.clone(),
                        span: slice.span,
                        norm,
                        mode: WearAttributionMode::Uniform,
                    });
                }
            }
        } else {
            fallback_latches.insert(display_id.clone(), false);
            if let Some(sampled) = sampled_grid {
                let cells = resample_area(
                    &sampled.cells,
                    LUMA_GRID_ROWS,
                    LUMA_GRID_COLS,
                    ledger.grid_rows,
                    ledger.grid_cols,
                );
                if let Some(cells) = cells {
                    if ledger.attribute_spatial(span, norm, &cells).is_ok() {
                        sampled_fallback_latches.insert(display_id.clone(), false);
                        attribution_mode = WearAttributionMode::Sampled;
                        actions.push(TrackerAction::Attribute {
                            display: display_id.clone(),
                            span,
                            norm,
                            mode: attribution_mode,
                        });
                    } else {
                        sampled_uniform_fallback(
                            sampled_fallback_latches,
                            &display_id,
                            span,
                            norm,
                            &mut actions,
                            ledger,
                        );
                    }
                } else {
                    sampled_uniform_fallback(
                        sampled_fallback_latches,
                        &display_id,
                        span,
                        norm,
                        &mut actions,
                        ledger,
                    );
                }
            } else {
                sampled_fallback_latches.insert(display_id.clone(), false);
                ledger.attribute_uniform(span, norm);
                actions.push(TrackerAction::Attribute {
                    display: display_id.clone(),
                    span,
                    norm,
                    mode: attribution_mode,
                });
            }
        }
        ledger.last_sample_at_epoch_s = Some(now_epoch_s);

        // ── Dwell tracking (dark = render_black stage or blanked phase) ───
        let is_dark = matches!(stage_kind, "render_black" | "blanked");
        let dwell_entry = state.dwell_start.entry(display_id.clone()).or_insert(None);
        match (is_dark, *dwell_entry) {
            (true, None) => *dwell_entry = Some(now_epoch_s),
            (false, Some(start)) => {
                let dwell_s = now_epoch_s.saturating_sub(start);
                if dwell_s >= short_cycle_s {
                    ledger.last_long_dwell_epoch_s = Some(now_epoch_s);
                    state.advisory_active.insert(display_id.clone(), false);
                }
                *dwell_entry = None;
            }
            (true, Some(_)) | (false, None) => {}
        }

        // ── Advisory (observed vs baseline, ONCE latch) ────────────────────
        // Formula lives in `dormant_core::wear::advisory_active` /
        // `hours_since_effective_dwell`, shared with
        // `dormant_web::routes::wear::summarize` (W1 review fix — the two
        // crates used to duplicate this arithmetic independently).
        let already_active = state
            .advisory_active
            .get(&display_id)
            .copied()
            .unwrap_or(false);
        let is_advisory_now = advisory_active(
            ledger.last_long_dwell_epoch_s,
            ledger.advisory_baseline_epoch_s,
            cfg.advisory_after,
            now_epoch_s,
        );
        if is_advisory_now && !already_active {
            let hours = hours_since_effective_dwell(
                ledger.last_long_dwell_epoch_s,
                ledger.advisory_baseline_epoch_s,
                now_epoch_s,
            );
            tracing::info!(event = "wear_advisory", display = %display_id, hours);
            actions.push(TrackerAction::EmitAdvisory {
                display: display_id.clone(),
                hours_since_long_dwell: hours,
            });
            state.advisory_active.insert(display_id.clone(), true);
        }

        // ── Persist / snapshot cadence ──────────────────────────────────────
        let last_persist = state
            .last_persist_epoch_s
            .get(&display_id)
            .copied()
            .unwrap_or(0);
        if now_epoch_s.saturating_sub(last_persist) >= persist_interval_s {
            actions.push(TrackerAction::Persist {
                display: display_id.clone(),
            });
            actions.push(TrackerAction::EmitSnapshot {
                display: display_id.clone(),
                total_on_hours: ledger.total_on_hours,
                sample_count: ledger.sample_count,
                attribution_mode,
            });
            state
                .last_persist_epoch_s
                .insert(display_id.clone(), now_epoch_s);
        }
    }

    actions
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn tick(
    state: &mut TrackerState,
    snapshot: &StateSnapshot,
    samples: &HashMap<DisplayId, Option<PanelState>>,
    cfg: &WearConfig,
    now_epoch_s: u64,
    monotonic_span: Duration,
    injected_grid: Option<&SampledGrid>,
    fallback: Option<SampleFallbackTag>,
    exposures: &HashMap<DisplayId, Vec<ScreensaverExposureSlice>>,
) -> Vec<TrackerAction> {
    let display = cfg
        .active_sampling
        .first_sampled_display()
        .map(|display| DisplayId(display.to_owned()));
    let mut injected_grids = HashMap::new();
    let mut fallbacks = HashMap::new();
    if let (Some(display), Some(sample)) = (display.as_ref(), injected_grid) {
        injected_grids.insert(display.clone(), sample.clone());
    }
    if let (Some(display), Some(fallback)) = (display, fallback) {
        fallbacks.insert(display, fallback);
    }
    tick_with_grids(
        state,
        snapshot,
        samples,
        cfg,
        now_epoch_s,
        monotonic_span,
        &injected_grids,
        &fallbacks,
        exposures,
    )
}

// ── Impure ledger load/create/persist (file I/O — the shell's job) ─────────────

/// Outcome of resolving a display's on-disk ledger status the first time the
/// tracker sees it.
struct LoadResult {
    ledger: WearLedger,
    /// `true` only when there was NO prior file at all (brand new panel) —
    /// corrupt-recovery and future-version fresh-starts do NOT re-seed
    /// (the panel was already being tracked, just unreadable).
    needs_seed: bool,
    /// `true` when the on-disk file must never be overwritten (future
    /// schema version, or a corrupt-file rename that itself failed).
    persist_readonly: bool,
}

struct LedgerContents {
    contents: String,
    persist_readonly: bool,
}

enum LedgerReadError {
    Absent,
    Unreadable {
        path: PathBuf,
        error: std::io::Error,
    },
}

/// Atomically write bytes to a ledger path using the same unique temporary
/// file discipline as regular persistence. Legacy adoption uses this to carry
/// the original JSON bytes forward without reserializing them.
fn write_atomic_bytes(dir: &Path, key: &str, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let final_path = dir.join(format!("wear-{key}.json"));
    let tmp_path = dir.join(tmp_filename(key));
    std::fs::write(&tmp_path, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o644))?;
    }
    std::fs::OpenOptions::new()
        .write(true)
        .open(&tmp_path)?
        .sync_all()?;
    std::fs::rename(&tmp_path, &final_path)?;
    #[cfg(unix)]
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

/// Add history only from the current panel bus and config display id.
/// Commit source keys with the summed values before source renames.
fn adopt_panel_ledgers(dir: &Path, key: &str, sources: &[String], result: &mut LoadResult) {
    for source in sources {
        let source_key = ledger_identity_key(source);
        if source_key == key {
            continue;
        }
        let canonical = dir.join(format!("wear-{source_key}.json"));
        let legacy = dir.join(format!("wear-{}.json", sanitize_identity_key(source)));
        // The loader uses a canonical file first.
        let path = if canonical.exists() {
            canonical.clone()
        } else {
            legacy.clone()
        };
        let contents = match std::fs::read(&path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                tracing::warn!(event = "wear_ledger_adoption_failed", source_key, error = %error);
                continue;
            }
        };
        let source_ledger = match serde_json::from_slice::<WearLedger>(&contents) {
            Ok(ledger) => ledger,
            Err(error) => {
                tracing::warn!(event = "wear_ledger_adoption_failed", source_key, error = %error);
                continue;
            }
        };
        let generation = format!("{source_key}:{}", source_ledger.advisory_baseline_epoch_s);
        let marker = ledger_adoption_key(&generation, &contents);
        if !result.ledger.adopted_sources.contains(&marker) {
            let prefix = format!("{generation}:");
            if result
                .ledger
                .adopted_sources
                .iter()
                .any(|prior| prior.starts_with(&prefix))
            {
                tracing::warn!(event = "wear_ledger_adoption_failed", source_key,
                    path = %path.display(), error = "source history changed after adoption; manual merge required");
                continue;
            }
            let mut merged = result.ledger.clone();
            if let Err(error) = merged.merge(&source_ledger) {
                tracing::warn!(event = "wear_ledger_adoption_failed", source_key, error = %error);
                continue;
            }
            merged.adopted_sources.push(marker);
            // The legacy alias can contain an older snapshot of canonical history.
            // Record it in the same commit to prevent duplicate history on subsequent starts.
            if path == canonical
                && legacy != canonical
                && let Ok(alias) = std::fs::read(&legacy)
                && let Ok(alias_ledger) = serde_json::from_slice::<WearLedger>(&alias)
            {
                let alias_generation =
                    format!("{source_key}:{}", alias_ledger.advisory_baseline_epoch_s);
                let alias_marker = ledger_adoption_key(&alias_generation, &alias);
                if !merged.adopted_sources.contains(&alias_marker) {
                    merged.adopted_sources.push(alias_marker);
                }
            }
            let write = serde_json::to_vec(&merged)
                .map_err(std::io::Error::other)
                .and_then(|bytes| write_atomic_bytes(dir, key, &bytes));
            if let Err(error) = write {
                tracing::warn!(event = "wear_ledger_adoption_failed", source_key, error = %error);
                continue;
            }
            result.ledger = merged;
            result.needs_seed = false;
            tracing::info!(
                event = "wear_ledger_adopted",
                source_key,
                hours = source_ledger.total_on_hours,
                samples = source_ledger.sample_count
            );
        }
        let migrated = path.with_extension("json.migrated");
        if migrated.exists() {
            tracing::warn!(
                event = "wear_ledger_adoption_failed",
                source_key,
                error = "migration backup already exists"
            );
        } else if let Err(error) = std::fs::rename(&path, &migrated) {
            tracing::warn!(event = "wear_ledger_adoption_failed", source_key, error = %error);
        }
    }
}

fn read_ledger_contents(
    dir: &Path,
    key: &str,
    legacy_key: &str,
    display_key: &str,
) -> Result<LedgerContents, LedgerReadError> {
    let path = dir.join(format!("wear-{key}.json"));
    let legacy_path = dir.join(format!("wear-{legacy_key}.json"));
    match std::fs::read_to_string(&path) {
        Ok(contents) => {
            if legacy_key != key && legacy_path.exists() {
                tracing::warn!(
                    event = "wear_ledger_legacy_ignored",
                    display = display_key,
                    canonical_path = %path.display(),
                    legacy_path = %legacy_path.display(),
                    "an unmigrated legacy wear ledger was found and ignored"
                );
            }
            Ok(LedgerContents {
                contents,
                persist_readonly: false,
            })
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if legacy_key == key {
                return Err(LedgerReadError::Absent);
            }
            match std::fs::read_to_string(&legacy_path) {
                Ok(contents) => {
                    let persist_readonly = match write_atomic_bytes(dir, key, contents.as_bytes()) {
                        Ok(()) => {
                            let migrated_path = legacy_path.with_extension("json.migrated");
                            if migrated_path.exists() {
                                tracing::warn!(
                                    event = "wear_ledger_migration_failed",
                                    display = display_key,
                                    legacy_path = %legacy_path.display(),
                                    migrated_path = %migrated_path.display(),
                                    error = "migration backup already exists"
                                );
                            } else if let Err(rename_error) =
                                std::fs::rename(&legacy_path, &migrated_path)
                            {
                                tracing::warn!(
                                    event = "wear_ledger_migration_failed",
                                    display = display_key,
                                    legacy_path = %legacy_path.display(),
                                    migrated_path = %migrated_path.display(),
                                    error = %rename_error
                                );
                            }
                            false
                        }
                        Err(write_error) => {
                            tracing::warn!(
                                event = "wear_ledger_migration_failed",
                                display = display_key,
                                legacy_path = %legacy_path.display(),
                                canonical_path = %path.display(),
                                error = %write_error
                            );
                            true
                        }
                    };
                    Ok(LedgerContents {
                        contents,
                        persist_readonly,
                    })
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    Err(LedgerReadError::Absent)
                }
                Err(error) => Err(LedgerReadError::Unreadable {
                    path: legacy_path,
                    error,
                }),
            }
        }
        Err(error) => Err(LedgerReadError::Unreadable { path, error }),
    }
}

/// Load `<dir>/wear-<key>.json`, or create a fresh ledger if absent,
/// corrupt, or a future schema version. A legacy sanitized-key ledger is
/// adopted once when the collision-resistant path is absent. See spec §5.2 /
/// §3.1. Pure math aside, this is impure (filesystem) — the shell calls it
/// once per display, the first time that display is observed.
#[allow(
    clippy::too_many_arguments,
    reason = "the load boundary receives the persisted identity, grid shape, and daemon-owned observation sink together"
)]
fn load_or_create_ledger(
    dir: &Path,
    key: &str,
    legacy_key: &str,
    identity: WearIdentity,
    panel_type: PanelType,
    rows: u16,
    cols: u16,
    now_epoch_s: u64,
    observations: &ObservationHub,
) -> LoadResult {
    let display_key = identity.key.clone();
    let LedgerContents {
        contents,
        persist_readonly,
    } = match read_ledger_contents(dir, key, legacy_key, &display_key) {
        Ok(contents) => contents,
        Err(LedgerReadError::Absent) => {
            return LoadResult {
                ledger: WearLedger::new(identity, panel_type, rows, cols, now_epoch_s),
                needs_seed: true,
                persist_readonly: false,
            };
        }
        Err(LedgerReadError::Unreadable { path, error }) => {
            tracing::warn!(
                event = "wear_ledger_unreadable",
                display = %display_key,
                path = %path.display(),
                error = %error
            );
            observations.emit(DaemonObservation::WearLedgerUnreadable {
                path,
                read_error: error.to_string(),
            });
            return LoadResult {
                ledger: WearLedger::new(identity, panel_type, rows, cols, now_epoch_s),
                needs_seed: false,
                persist_readonly: true,
            };
        }
    };

    let path = dir.join(format!("wear-{key}.json"));

    match serde_json::from_str::<WearLedger>(&contents) {
        Ok(ledger) if ledger.schema_version > WEAR_SCHEMA_VERSION => {
            tracing::warn!(
                event = "wear_ledger_future_version",
                display = %display_key,
                on_disk_version = ledger.schema_version,
                supported_version = WEAR_SCHEMA_VERSION,
            );
            LoadResult {
                ledger: WearLedger::new(identity, panel_type, rows, cols, now_epoch_s),
                needs_seed: false,
                persist_readonly: true,
            }
        }
        Ok(mut ledger) => {
            // The storage key identifies the persisted panel, while the config binding
            // is current runtime metadata. Retaining a v0.1 `None` here makes the web
            // summary report uniform even when this ledger receives sampled grids.
            if ledger.identity != identity {
                tracing::debug!(
                    event = "wear_identity_refreshed",
                    display = %display_key,
                    from_config_display_id = ?ledger.identity.config_display_id,
                    to_config_display_id = ?identity.config_display_id,
                );
            }
            ledger.identity = identity;
            // panel_type is config-declared (spec: never auto-detected) —
            // a ledger persisted before the operator set the field carries
            // Unknown forever unless we adopt the config value here.
            if ledger.panel_type != panel_type {
                tracing::debug!(
                    event = "wear_panel_type_updated",
                    display = %display_key,
                    from = ?ledger.panel_type,
                    to = ?panel_type,
                );
                ledger.panel_type = panel_type;
            }
            LoadResult {
                ledger,
                needs_seed: false,
                persist_readonly,
            }
        }
        Err(_) => {
            let corrupt_path = dir.join(format!("wear-{key}.json.corrupt.{now_epoch_s}"));
            match std::fs::rename(&path, &corrupt_path) {
                Ok(()) => {
                    tracing::warn!(event = "wear_ledger_corrupt", display = %display_key);
                    LoadResult {
                        ledger: WearLedger::new(identity, panel_type, rows, cols, now_epoch_s),
                        needs_seed: false,
                        persist_readonly,
                    }
                }
                Err(e) => {
                    // Spec §5.2 pins `wear_ledger_corrupt` for the WHOLE
                    // corrupt-handling path — including this rename-itself-
                    // fails sub-case (T7 review S1). This is arguably the
                    // more interesting incident (corrupt bytes AND a fresh
                    // in-memory ledger now coexist, silently) and an
                    // operator grepping for `wear_ledger_corrupt` must not
                    // miss it.
                    tracing::warn!(event = "wear_ledger_corrupt", display = %display_key, error = %e);
                    observations.emit(DaemonObservation::WearLedgerCorrupt {
                        path,
                        rename_error: e.to_string(),
                    });
                    LoadResult {
                        ledger: WearLedger::new(identity, panel_type, rows, cols, now_epoch_s),
                        needs_seed: false,
                        persist_readonly: true,
                    }
                }
            }
        }
    }
}

/// Process-wide counter disambiguating concurrent `persist_ledger` calls for
/// the SAME key within this process (issue #94 — a shared `wear-<key>.json.tmp`
/// let two in-flight persists for one display interleave their write/rename
/// and rename a blend into place, e.g. shutdown's `persist_all_dirty` racing
/// a periodic `Persist` action for the same display).
static PERSIST_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Derive this write's tmp filename: unique per call (pid + a process-global
/// sequence number) so concurrent persists for the same `key` never share a
/// tmp path. Pure — split out so the uniqueness property is unit-testable
/// without racing real threads.
fn tmp_filename(key: &str) -> String {
    let seq = PERSIST_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("wear-{key}.json.tmp.{}.{seq}", std::process::id())
}

/// Atomically persist `ledger` to `<dir>/wear-<key>.json` (tmp+rename, same
/// dir, mode 0644 on Unix). Creates `dir` if missing. Each call writes to its
/// own uniquely-named tmp file (see [`tmp_filename`]) so two concurrent
/// persists for the same `key` can never interleave a write/rename pair.
fn persist_ledger(dir: &Path, key: &str, ledger: &WearLedger) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let final_path = dir.join(format!("wear-{key}.json"));
    let tmp_path = dir.join(tmp_filename(key));
    let json = serde_json::to_string(ledger)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    std::fs::write(&tmp_path, json)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o644))?;
    }
    std::fs::rename(&tmp_path, &final_path)?;
    Ok(())
}

/// `true` for a filename produced by [`tmp_filename`] — `wear-<key>.json.tmp.<pid>.<seq>`
/// — and `false` for a final ledger (`wear-<key>.json`) or any unrelated file.
/// Pure — the sweep's matching logic, unit-testable without touching a
/// filesystem or racing threads.
fn is_wear_persist_tmp(name: &str) -> bool {
    name.starts_with("wear-") && name.contains(".json.tmp.")
}

/// Remove orphaned `wear-*.json.tmp.*` files (issue #94 follow-up — the
/// per-call unique tmp name in [`tmp_filename`] means a persist that crashed
/// between `write` and `rename` leaves a tmp file with no `rename` ever
/// coming to claim it; the OLD fixed-name scheme self-cleaned by
/// overwriting on the next persist, so this sweep replaces that accidental
/// property). Only removes files older than 1 hour — the age guard means a
/// concurrently-running second daemon process's in-flight tmp write (which
/// this process cannot distinguish from a truly orphaned one by name alone)
/// is never deleted out from under it. Mirrors the identical precedent at
/// `dormant-web::prune_stale_temps`.
fn prune_stale_wear_temps(dir: &Path) {
    let Some(cutoff) = std::time::SystemTime::now().checked_sub(Duration::from_secs(3600)) else {
        return;
    };
    prune_wear_temps_before(dir, cutoff);
}

fn prune_wear_temps_before(dir: &Path, cutoff: std::time::SystemTime) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };

    let mut pruned: u64 = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !is_wear_persist_tmp(&name_str) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if modified < cutoff && std::fs::remove_file(entry.path()).is_ok() {
            pruned += 1;
        }
    }
    if pruned > 0 {
        tracing::debug!(event = "wear_tmp_pruned", count = pruned);
    }
}

#[cfg(test)]
#[allow(
    clippy::float_cmp,
    reason = "test literals are exact by construction (0.0 attribution factors, direct \
              round-trip of an unmodified f64 field) — no accumulated float error to tolerate"
)]
mod tests {
    use super::*;
    use dormant_core::rules::DisplaySnapshot;

    fn fresh_ledger(display: &DisplayId, now: u64) -> WearLedger {
        WearLedger::new(
            WearIdentity {
                key: ledger_identity_key(&display.0),
                display_name: display.0.clone(),
                config_display_id: Some(display.0.clone()),
            },
            PanelType::Unknown,
            9,
            16,
            now,
        )
    }

    #[test]
    fn shared_handle_publishes_wear_under_the_resolved_panel_key() {
        let display = DisplayId("mon".into());
        let mut state = TrackerState::default();
        state.storage_key.insert(display.clone(), "id-41".into());
        let mut ledger = fresh_ledger(&display, 0);
        ledger.identity.key = "id-41".into();
        ledger.attribute_uniform(Duration::from_secs(3600), 0.5);
        state.ledgers.insert(display, ledger);
        let handle = WearHandle::default();

        sync_handle(&state, &handle);

        let snapshot = handle.read().unwrap();
        assert_eq!(
            snapshot.get("id-41").map(|ledger| ledger.total_on_hours),
            Some(0.5),
            "IPC wear must be current and keyed by panel identity"
        );
    }

    #[cfg(feature = "render")]
    #[test]
    fn sync_heat_snapshots_publishes_configured_ledgers_only() {
        let configured_id = DisplayId("configured".into());
        let unconfigured_id = DisplayId("unconfigured".into());
        let mut configured = fresh_ledger(&configured_id, 0);
        configured.cells[0].wear_hours = 3.5;
        let mut unconfigured = fresh_ledger(&unconfigured_id, 0);
        unconfigured.identity.config_display_id = None;
        let mut state = TrackerState::default();
        state.ledgers.insert(configured_id, configured.clone());
        state.ledgers.insert(unconfigured_id.clone(), unconfigured);
        let handle = Arc::new(std::sync::RwLock::new(HashMap::new()));

        sync_heat_snapshots(&state, &handle);

        let snapshots = handle.read().unwrap();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(
            snapshots.get(&DisplayId("configured".into())),
            Some(
                &dormant_core::spatial_grid::HeatGrid::new(
                    configured.grid_rows,
                    configured.grid_cols,
                    configured.heat_map(),
                )
                .unwrap()
            )
        );
        assert!(!snapshots.contains_key(&unconfigured_id));
    }

    fn snapshot_with(display: &DisplayId, phase: &str, stage: Option<StageInfo>) -> StateSnapshot {
        StateSnapshot {
            sensors: Vec::new(),
            zones: Vec::new(),
            displays: vec![(
                display.0.clone(),
                DisplaySnapshot {
                    phase: phase.to_string(),
                    inhibited: false,
                    paused: false,
                    cmd_gen: 0,
                    scope: dormant_core::config::DisplayScope::Private,
                    owned: true,
                    observed_input_code: None,
                    panel_state: None,
                    controllers: Vec::new(),
                    wake_attempts: 0,
                    last_blank_failed: false,
                    stage,
                    rules: Vec::new(),
                },
            )],
            pending_reload: None,
            rollback: None,
            kvm: None,
            wear_sampling_status: None,
        }
    }

    fn snapshot_with_two(
        display_a: &DisplayId,
        display_b: &DisplayId,
        phase: &str,
    ) -> StateSnapshot {
        let mut snapshot = snapshot_with(display_a, phase, None);
        let second = snapshot_with(display_b, phase, None)
            .displays
            .pop()
            .expect("second display fixture");
        snapshot.displays.push(second);
        snapshot
    }

    fn find_attribute(actions: &[TrackerAction], display: &DisplayId) -> Option<(Duration, f64)> {
        actions.iter().find_map(|a| match a {
            TrackerAction::Attribute {
                display: d,
                span,
                norm,
                ..
            } if d == display => Some((*span, *norm)),
            _ => None,
        })
    }

    // ── Test fixtures: minimal Config + fake CommandSink (M1/M2 tests) ───────

    /// A valid but otherwise-empty `Config` — `ensure_ledgers_loaded` only
    /// reads `.displays` and `.wear` from it.
    fn minimal_config() -> Config {
        Config {
            coordination: dormant_core::config::CoordinationConfig::default(),
            config_version: 1,
            daemon: dormant_core::config::schema::DaemonConfig::default(),
            sensors: indexmap::IndexMap::new(),
            zones: indexmap::IndexMap::new(),
            displays: indexmap::IndexMap::new(),
            rules: indexmap::IndexMap::new(),
            wear: WearConfig::default(),
            notifications: dormant_core::config::schema::NotificationsConfig::default(),
            watchdog: dormant_core::config::schema::WatchdogConfig::default(),
            audio: dormant_core::config::schema::AudioConfig::default(),
            keymap: dormant_core::config::KeymapConfig::default(),
            input_filter: dormant_core::config::InputFilterConfig::default(),
            publish: dormant_core::config::PublishConfig::default(),
        }
    }

    /// A `DisplayConfig` with the given controller chain and otherwise
    /// harmless defaults — built via struct literal (no `toml` dependency
    /// needed in this crate) since `DisplayConfig` has no `Default` impl.
    fn display_config_with_controllers(
        controllers: &[&str],
    ) -> dormant_core::config::schema::DisplayConfig {
        dormant_core::config::schema::DisplayConfig {
            output_panel: None,
            scope: dormant_core::config::DisplayScope::default(),
            shared_input_code: None,
            shared_input_write_code: None,
            shared_peer_input_code: None,
            input_lock: None,
            input_lock_topic: None,
            shared_peer_input_write_code: None,
            hooks: dormant_core::config::HookSlots::default(),
            controllers: controllers.iter().map(|s| (*s).to_string()).collect(),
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
            power_off_opt_in: false,
            compositor_output: None,
            sampling: None,
        }
    }

    /// A `CommandSink` test double whose only behavior is a scripted
    /// `panel_identity()` — everything else is a harmless no-op/empty
    /// default, since only `ensure_ledgers_loaded`'s identity-resolution
    /// call site is under test here.
    struct FakeCommandSink {
        identity: Option<String>,
        wear: Option<String>,
    }

    #[async_trait::async_trait]
    impl CommandSink for FakeCommandSink {
        async fn blank(
            &self,
            _mode: dormant_core::types::BlankMode,
        ) -> Result<(), dormant_core::types::CmdFailure> {
            Ok(())
        }

        async fn wake(&self) -> Result<(), dormant_core::types::CmdFailure> {
            Ok(())
        }

        fn controller_health(&self) -> Vec<dormant_core::rules::ControllerHealth> {
            Vec::new()
        }

        fn panel_identity(&self) -> Option<String> {
            self.identity.clone()
        }

        fn wear_identity(&self) -> Option<String> {
            self.wear.clone().or_else(|| self.panel_identity())
        }

        fn claim_identity(&self) -> Option<String> {
            self.wear.clone()
        }
    }

    /// Build an executors map from `(display, scripted panel_identity)`
    /// pairs.
    fn fake_executors(
        entries: &[(&DisplayId, Option<&str>)],
    ) -> HashMap<DisplayId, Arc<dyn CommandSink>> {
        entries
            .iter()
            .map(|(id, ident)| {
                let sink: Arc<dyn CommandSink> = Arc::new(FakeCommandSink {
                    identity: ident.map(|s| (*s).to_string()),
                    wear: None,
                });
                ((*id).clone(), sink)
            })
            .collect()
    }

    // ── Tracing-capture helper (S1/S2 log-literal pins) ─────────────────────

    /// A `MakeWriter` + `io::Write` that appends into a shared in-memory
    /// buffer — used to capture `tracing` output for a single test via
    /// `tracing::subscriber::with_default` (thread-local, so parallel tests
    /// in this same process never interfere with each other's capture).
    #[derive(Clone)]
    struct CaptureWriter(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for CaptureWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CaptureWriter {
        type Writer = Self;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// Run `f` under a scoped `tracing` subscriber and return everything it
    /// logged, formatted as text. Scoped (not global) so this cannot race
    /// other tests' `tracing` state under `cargo test`'s default
    /// multi-threaded runner.
    fn capture_tracing<F: FnOnce()>(f: F) -> String {
        let buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            // `wear_sample_fallback` is emitted at `debug!` — the default
            // max level must be raised explicitly or debug-level events
            // are silently dropped before ever reaching the writer.
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer(CaptureWriter(buf.clone()))
            .finish();
        tracing::subscriber::with_default(subscriber, f);
        let bytes = buf.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap_or_default()
    }

    #[tokio::test]
    async fn panel_readback_is_skipped_when_blanked_but_used_during_grace() {
        let display = DisplayId("mon".into());
        let sink = dormant_core::fakes::ExerciseSink::new();
        let readback = PanelState {
            brightness: Some(34),
            ..PanelState::default()
        };
        sink.push_read_state(Some(readback.clone()));
        let sink: Arc<dyn CommandSink> = Arc::new(sink);
        let executors = HashMap::from([(display.clone(), sink)]);
        let cfg = WearConfig::default();

        let blanked =
            collect_samples(&snapshot_with(&display, "blanked", None), &executors, &cfg).await;
        assert_eq!(
            blanked.get(&display),
            Some(&None),
            "a blanked display must not read brightness"
        );
        let grace =
            collect_samples(&snapshot_with(&display, "grace", None), &executors, &cfg).await;
        assert_eq!(
            grace.get(&display),
            Some(&Some(readback)),
            "a display in grace must use its controller readback"
        );
    }

    #[test]
    fn active_phase_attributes_with_read_brightness() {
        let display = DisplayId("mon".into());
        let mut state = TrackerState::default();
        state
            .ledgers
            .insert(display.clone(), fresh_ledger(&display, 0));
        let snapshot = snapshot_with(&display, "active", None);
        let mut samples = HashMap::new();
        samples.insert(
            display.clone(),
            Some(PanelState {
                power: None,
                brightness: Some(80),
            }),
        );
        let cfg = WearConfig::default();
        let actions = tick(
            &mut state,
            &snapshot,
            &samples,
            &cfg,
            1_000_060,
            Duration::from_secs(60),
            None,
            None,
            &HashMap::new(),
        );
        let (_, norm) = find_attribute(&actions, &display).expect("Attribute action");
        assert!((norm - 0.8).abs() < 1e-9);
    }

    #[test]
    fn plural_sample_for_a_applies_only_to_ledger_a() {
        let display_a = DisplayId("oled-a".into());
        let display_b = DisplayId("oled-b".into());
        let mut state = TrackerState::default();
        state
            .ledgers
            .insert(display_a.clone(), fresh_ledger(&display_a, 0));
        state
            .ledgers
            .insert(display_b.clone(), fresh_ledger(&display_b, 0));
        let mut cfg = WearConfig::default();
        cfg.active_sampling.enabled = true;
        cfg.active_sampling.sampled_displays = vec![display_a.0.clone(), display_b.0.clone()];
        let sample_a = SampledGrid {
            grid: LumaGrid::new(vec![0.2; usize::from(LUMA_GRID_ROWS * LUMA_GRID_COLS)])
                .expect("sample A grid"),
            captured_at: Tick::now(),
            phase_at_capture: dormant_core::state_machine::Phase::Active,
        };

        let grids = HashMap::from([(display_a.clone(), sample_a.clone())]);
        let actions = tick_with_grids(
            &mut state,
            &snapshot_with_two(&display_a, &display_b, "active"),
            &HashMap::new(),
            &cfg,
            60,
            Duration::from_secs(60),
            &grids,
            &HashMap::new(),
            &HashMap::new(),
        );

        assert!(actions.iter().any(|action| matches!(
            action,
            TrackerAction::SampledSelection { display, sample }
                if display == &display_a && sample == &sample_a
        )));
        assert!(!actions.iter().any(|action| matches!(
            action,
            TrackerAction::SampledSelection { display, .. } if display == &display_b
        )));
    }

    #[test]
    fn plural_sample_for_b_applies_only_to_ledger_b() {
        let display_a = DisplayId("oled-a".into());
        let display_b = DisplayId("oled-b".into());
        let mut state = TrackerState::default();
        state
            .ledgers
            .insert(display_a.clone(), fresh_ledger(&display_a, 0));
        state
            .ledgers
            .insert(display_b.clone(), fresh_ledger(&display_b, 0));
        let mut cfg = WearConfig::default();
        cfg.active_sampling.enabled = true;
        cfg.active_sampling.sampled_displays = vec![display_a.0.clone(), display_b.0.clone()];
        let sample_b = SampledGrid {
            grid: LumaGrid::new(vec![0.8; usize::from(LUMA_GRID_ROWS * LUMA_GRID_COLS)])
                .expect("sample B grid"),
            captured_at: Tick::now(),
            phase_at_capture: dormant_core::state_machine::Phase::Active,
        };

        let grids = HashMap::from([(display_b.clone(), sample_b.clone())]);
        let actions = tick_with_grids(
            &mut state,
            &snapshot_with_two(&display_a, &display_b, "active"),
            &HashMap::new(),
            &cfg,
            60,
            Duration::from_secs(60),
            &grids,
            &HashMap::new(),
            &HashMap::new(),
        );

        assert!(actions.iter().any(|action| matches!(
            action,
            TrackerAction::SampledSelection { display, sample }
                if display == &display_b && sample == &sample_b
        )));
        assert!(!actions.iter().any(|action| matches!(
            action,
            TrackerAction::SampledSelection { display, .. } if display == &display_a
        )));
    }

    #[test]
    fn sampled_active_and_grace_select_sampled_over_uniform() {
        let boundary = Tick::now();
        let sample = SampledGrid {
            grid: LumaGrid::new(vec![0.5; 9 * 16]).unwrap(),
            captured_at: boundary,
            phase_at_capture: dormant_core::state_machine::Phase::Active,
        };

        let (fresh, fallback) =
            filter_sample_for_tick(Some(&sample), boundary, Duration::from_secs(120));

        assert!(fallback.is_none());
        for phase in ["active", "grace"] {
            let display = DisplayId(phase.into());
            let mut state = TrackerState::default();
            state
                .ledgers
                .insert(display.clone(), fresh_ledger(&display, 0));
            let mut cfg = WearConfig::default();
            cfg.active_sampling.enabled = true;
            cfg.active_sampling.sampled_display = Some(display.0.clone());
            let actions = tick(
                &mut state,
                &snapshot_with(&display, phase, None),
                &HashMap::new(),
                &cfg,
                u64::MAX,
                Duration::from_secs(60),
                fresh,
                fallback,
                &HashMap::new(),
            );
            assert!(actions.iter().any(|action| matches!(
                action,
                TrackerAction::SampledSelection { display: selected, sample: selected_sample }
                    if selected == &display && selected_sample == &sample
            )));
        }
    }

    #[test]
    fn sampled_wear_requires_both_enabled_sampling_and_a_selected_display() {
        let display = DisplayId("mon".into());
        let snapshot = snapshot_with(&display, "active", None);
        let grids = HashMap::from([(
            display.clone(),
            SampledGrid {
                grid: LumaGrid::new(vec![0.0; 9 * 16]).unwrap(),
                captured_at: Tick::now(),
                phase_at_capture: dormant_core::state_machine::Phase::Active,
            },
        )]);
        for (enabled, selected) in [(false, "mon"), (true, "other")] {
            let mut state = TrackerState::default();
            state
                .ledgers
                .insert(display.clone(), fresh_ledger(&display, 0));
            let mut cfg = WearConfig {
                fallback_brightness: 0.5,
                ..WearConfig::default()
            };
            cfg.active_sampling.enabled = enabled;
            cfg.active_sampling.sampled_display = Some(selected.into());

            let _ = tick_with_grids(
                &mut state,
                &snapshot,
                &HashMap::new(),
                &cfg,
                3600,
                Duration::from_secs(60),
                &grids,
                &HashMap::new(),
                &HashMap::new(),
            );
            assert!(
                (state.ledgers[&display].total_on_hours - 0.5 / 60.0).abs() < 1e-12,
                "a grid must not suppress uniform wear unless sampling is enabled for this display"
            );
        }
    }

    #[test]
    fn sampled_grid_resamples_before_spatial_attribution_for_non_default_ledger() {
        let display = DisplayId("mon".into());
        let source_cells = (0..LUMA_GRID_ROWS)
            .flat_map(|_| {
                (0..LUMA_GRID_COLS).map(|column| match column {
                    0..=3 => 0.0,
                    4..=7 => 0.25,
                    8..=11 => 0.5,
                    _ => 1.0,
                })
            })
            .collect::<Vec<_>>();
        let grid = LumaGrid::new(source_cells).expect("16x9 source grid");
        let resampled = resample_area(&grid.cells, LUMA_GRID_ROWS, LUMA_GRID_COLS, 3, 4)
            .expect("valid source grid resamples");
        assert_eq!(resampled.len(), 3 * 4);

        let mut state = TrackerState::default();
        state.ledgers.insert(
            display.clone(),
            WearLedger::new(
                WearIdentity {
                    key: display.0.clone(),
                    display_name: display.0.clone(),
                    config_display_id: Some(display.0.clone()),
                },
                PanelType::Unknown,
                3,
                4,
                0,
            ),
        );
        let mut cfg = WearConfig {
            grid_rows: 3,
            grid_cols: 4,
            ..WearConfig::default()
        };
        cfg.active_sampling.enabled = true;
        cfg.active_sampling.sampled_display = Some(display.0.clone());
        let mut brightness_samples = HashMap::new();
        brightness_samples.insert(
            display.clone(),
            Some(PanelState {
                power: None,
                brightness: Some(100),
            }),
        );
        let sampled_grid = SampledGrid {
            grid,
            captured_at: Tick::now(),
            phase_at_capture: dormant_core::state_machine::Phase::Active,
        };

        let _actions = tick(
            &mut state,
            &snapshot_with(&display, "active", None),
            &brightness_samples,
            &cfg,
            60,
            Duration::from_secs(60),
            Some(&sampled_grid),
            None,
            &HashMap::new(),
        );

        let ledger = state.ledgers.get(&display).expect("ledger remains loaded");
        assert_eq!(ledger.cells.len(), 3 * 4);
        assert_eq!(ledger.sample_count, 1);
        for (cell, expected_luma) in ledger
            .cells
            .iter()
            .zip([0.0, 0.25, 0.5, 1.0].iter().cycle())
        {
            assert!((cell.wear_hours - (expected_luma * 60.0 / 3600.0)).abs() < 1e-9);
        }
    }

    #[test]
    fn sampled_attribution_mode_uses_only_spatial_attribution() {
        let display = DisplayId("mon".into());
        let mut state = TrackerState::default();
        state
            .ledgers
            .insert(display.clone(), fresh_ledger(&display, 0));
        let mut cfg = WearConfig::default();
        cfg.active_sampling.enabled = true;
        cfg.active_sampling.sampled_display = Some(display.0.clone());
        let mut brightness_samples = HashMap::new();
        brightness_samples.insert(
            display.clone(),
            Some(PanelState {
                power: None,
                brightness: Some(100),
            }),
        );
        let sampled_grid = SampledGrid {
            grid: LumaGrid::new(vec![0.5; usize::from(LUMA_GRID_ROWS * LUMA_GRID_COLS)])
                .expect("16x9 sampled grid"),
            captured_at: Tick::now(),
            phase_at_capture: dormant_core::state_machine::Phase::Active,
        };

        let actions = tick(
            &mut state,
            &snapshot_with(&display, "grace", None),
            &brightness_samples,
            &cfg,
            60,
            Duration::from_secs(60),
            Some(&sampled_grid),
            None,
            &HashMap::new(),
        );

        assert!(actions.iter().any(|action| matches!(
            action,
            TrackerAction::Attribute {
                display: attributed,
                mode: WearAttributionMode::Sampled,
                ..
            } if attributed == &display
        )));
        assert_eq!(
            actions
                .iter()
                .filter(|action| matches!(action, TrackerAction::Attribute { .. }))
                .count(),
            1
        );
        let ledger = state.ledgers.get(&display).expect("ledger remains loaded");
        assert_eq!(ledger.sample_count, 1);
        assert!(
            ledger
                .cells
                .iter()
                .all(|cell| (cell.wear_hours - (0.5 * 60.0 / 3600.0)).abs() < 1e-9)
        );
    }

    #[test]
    fn sampled_stale_or_missing_attribution_mode_uses_only_uniform_attribution() {
        let display = DisplayId("mon".into());
        for fallback in [SampleFallbackTag::Stale, SampleFallbackTag::Missing] {
            let mut state = TrackerState::default();
            state
                .ledgers
                .insert(display.clone(), fresh_ledger(&display, 0));
            let mut cfg = WearConfig::default();
            cfg.active_sampling.enabled = true;
            cfg.active_sampling.sampled_display = Some(display.0.clone());
            let mut samples = HashMap::new();
            samples.insert(
                display.clone(),
                Some(PanelState {
                    power: None,
                    brightness: Some(100),
                }),
            );

            let actions = tick(
                &mut state,
                &snapshot_with(&display, "active", None),
                &samples,
                &cfg,
                60,
                Duration::from_secs(60),
                None,
                Some(fallback),
                &HashMap::new(),
            );

            assert!(actions.iter().any(|action| matches!(
                action,
                TrackerAction::Attribute {
                    display: attributed,
                    mode: WearAttributionMode::Uniform,
                    ..
                } if attributed == &display
            )));
            assert_eq!(
                actions
                    .iter()
                    .filter(|action| matches!(action, TrackerAction::Attribute { .. }))
                    .count(),
                1
            );
            let ledger = state.ledgers.get(&display).expect("ledger remains loaded");
            assert_eq!(ledger.sample_count, 1);
            assert!(
                ledger
                    .cells
                    .iter()
                    .all(|cell| (cell.wear_hours - (60.0 / 3600.0)).abs() < 1e-9)
            );
        }
    }

    #[test]
    fn sampled_luma_fallback_warns_on_the_first_failed_sample() {
        let display = DisplayId("mon".into());
        let mut latches = HashMap::new();
        let mut actions = Vec::new();
        let mut ledger = fresh_ledger(&display, 0);

        let log = capture_tracing(|| {
            sampled_uniform_fallback(
                &mut latches,
                &display,
                Duration::from_secs(60),
                0.5,
                &mut actions,
                &mut ledger,
            );
        });

        assert!(
            log.contains("wear_sampled_luma_fallback"),
            "the first failed sample in an episode must warn immediately: {log}"
        );
    }

    #[test]
    fn sampled_zero_dimension_ledger_degrades_without_double_attribution() {
        let dir = tempfile::tempdir().expect("temporary ledger directory");
        let display = DisplayId("mon".into());
        let identity = WearIdentity {
            key: display.0.clone(),
            display_name: display.0.clone(),
            config_display_id: Some(display.0.clone()),
        };
        let persisted = WearLedger::new(identity.clone(), PanelType::Unknown, 0, 0, 0);
        std::fs::write(
            dir.path().join("wear-mon.json"),
            serde_json::to_string(&persisted).expect("serializable zero-dimension ledger"),
        )
        .expect("write persisted ledger");
        let loaded = load_or_create_ledger(
            dir.path(),
            "mon",
            "mon",
            identity,
            PanelType::Unknown,
            0,
            0,
            60,
            &ObservationHub::new(1),
        );
        assert_eq!((loaded.ledger.grid_rows, loaded.ledger.grid_cols), (0, 0));

        let mut state = TrackerState::default();
        state.ledgers.insert(display.clone(), loaded.ledger);
        let mut cfg = WearConfig {
            grid_rows: 0,
            grid_cols: 0,
            ..WearConfig::default()
        };
        cfg.active_sampling.enabled = true;
        cfg.active_sampling.sampled_display = Some(display.0.clone());
        let mut brightness_samples = HashMap::new();
        brightness_samples.insert(
            display.clone(),
            Some(PanelState {
                power: None,
                brightness: Some(100),
            }),
        );
        let sampled_grid = SampledGrid {
            grid: LumaGrid::new(vec![0.5; 9 * 16]).expect("16x9 sampled grid"),
            captured_at: Tick::now(),
            phase_at_capture: dormant_core::state_machine::Phase::Active,
        };

        let snapshot = snapshot_with(&display, "active", None);
        let mut actions = Vec::new();
        let log = capture_tracing(|| {
            actions = tick(
                &mut state,
                &snapshot,
                &brightness_samples,
                &cfg,
                60,
                Duration::from_secs(60),
                Some(&sampled_grid),
                None,
                &HashMap::new(),
            );
            let _ = tick(
                &mut state,
                &snapshot,
                &brightness_samples,
                &cfg,
                120,
                Duration::from_secs(60),
                Some(&sampled_grid),
                None,
                &HashMap::new(),
            );
        });

        assert!(actions.iter().any(|action| matches!(
            action,
            TrackerAction::Attribute {
                display: attributed,
                mode: WearAttributionMode::Uniform,
                ..
            } if attributed == &display
        )));
        assert_eq!(
            actions
                .iter()
                .filter(|action| matches!(action, TrackerAction::Attribute { .. }))
                .count(),
            1
        );
        assert_eq!(
            state
                .ledgers
                .get(&display)
                .expect("ledger remains loaded")
                .sample_count,
            2
        );
        assert_eq!(log.matches("wear_sampled_luma_fallback").count(), 1);
        assert!(log.contains("ledger_grid_rows"), "{log}");
        assert!(log.contains("ledger_grid_cols"), "{log}");
    }

    #[test]
    fn suspended_sampler_status_forces_uniform_attribution_with_suspended_tag() {
        let display = DisplayId("mon".into());
        let mut state = TrackerState::default();
        state
            .ledgers
            .insert(display.clone(), fresh_ledger(&display, 0));
        let mut cfg = WearConfig::default();
        cfg.active_sampling.enabled = true;
        cfg.active_sampling.sampled_display = Some(display.0.clone());
        let (status_tx, status_rx) = watch::channel(None);
        status_tx.send_replace(Some(crate::active_sampler::SamplerStatus {
            state: crate::active_sampler::SamplingState::Suspended,
            last_capture: None,
            uniform_reason: Some(crate::active_sampler::WEAR_SAMPLING_SUSPENDED),
            bound_display: Some(display.0.clone()),
            compositor_output: None,
            granted_at: None,
            source_gate: None,
        }));
        let fallback = sampler_status_fallback(status_rx.borrow().as_ref());
        let mut samples = HashMap::new();
        samples.insert(
            display.clone(),
            Some(PanelState {
                power: None,
                brightness: Some(100),
            }),
        );

        let actions = tick(
            &mut state,
            &snapshot_with(&display, "active", None),
            &samples,
            &cfg,
            60,
            Duration::from_secs(60),
            None,
            fallback,
            &HashMap::new(),
        );

        assert!(actions.iter().any(|action| matches!(
            action,
            TrackerAction::UniformSelection {
                fallback: Some(SampleFallbackTag::Suspended),
                ..
            }
        )));
        assert!(actions.iter().any(|action| matches!(
            action,
            TrackerAction::Attribute {
                mode: WearAttributionMode::Uniform,
                ..
            }
        )));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn source_gate_uniform_attribution() {
        use crate::active_sampler::source_gate::SourceGate;
        use crate::active_sampler::{SamplerStatus, SamplingState};

        let display = DisplayId("mon".into());
        let span = Duration::from_secs(60);
        let max_age = span.saturating_mul(2);

        let status = |gate| SamplerStatus {
            state: SamplingState::Streaming,
            last_capture: None,
            uniform_reason: None,
            bound_display: Some(display.0.clone()),
            compositor_output: None,
            granted_at: None,
            source_gate: gate,
        };

        // ── matched → sampled: gate open, fresh grid attributed spatially ──
        let mut state = TrackerState::default();
        state
            .ledgers
            .insert(display.clone(), fresh_ledger(&display, 0));
        let mut cfg = WearConfig::default();
        cfg.active_sampling.enabled = true;
        cfg.active_sampling.sampled_display = Some(display.0.clone());
        let matched = status(Some(SourceGate::Matched));
        assert!(sampler_status_fallback(Some(&matched)).is_none());
        let fresh_grid = SampledGrid {
            grid: LumaGrid::new(vec![0.5; usize::from(LUMA_GRID_ROWS * LUMA_GRID_COLS)])
                .expect("16x9 sampled grid"),
            captured_at: Tick::now(),
            phase_at_capture: dormant_core::state_machine::Phase::Active,
        };
        let mut brightness = HashMap::new();
        brightness.insert(
            display.clone(),
            Some(PanelState {
                power: None,
                brightness: Some(100),
            }),
        );
        let matched_actions = tick(
            &mut state,
            &snapshot_with(&display, "active", None),
            &brightness,
            &cfg,
            60,
            span,
            Some(&fresh_grid),
            sampler_status_fallback(Some(&matched)),
            &HashMap::new(),
        );
        assert!(matched_actions.iter().any(|a| matches!(
            a,
            TrackerAction::SampledSelection { display: d, .. } if d == &display
        )));
        assert!(matched_actions.iter().any(|a| matches!(
            a,
            TrackerAction::Attribute {
                display: d,
                mode: WearAttributionMode::Sampled,
                ..
            } if d == &display
        )));

        // ── mismatch / unknown → UniformSelection with EXACT tag, Uniform, full span ──
        let mismatched = status(Some(SourceGate::Mismatched {
            observed: "hdmi2".into(),
        }));
        let unknown = status(Some(SourceGate::Unknown {
            reason: "poll_failed",
        }));
        assert_eq!(
            sampler_status_fallback(Some(&mismatched)),
            Some(SampleFallbackTag::SourceMismatch),
        );
        assert_eq!(
            sampler_status_fallback(Some(&mismatched)).unwrap().as_str(),
            "source_mismatch",
        );
        assert_eq!(
            sampler_status_fallback(Some(&unknown)),
            Some(SampleFallbackTag::SourceUnknown),
        );
        assert_eq!(
            sampler_status_fallback(Some(&unknown)).unwrap().as_str(),
            "source_unknown",
        );

        // source-gate outranks suspended: a gated-but-suspended status still tags the gate.
        let gated_suspended = SamplerStatus {
            state: SamplingState::Suspended,
            last_capture: None,
            uniform_reason: Some(crate::active_sampler::WEAR_SAMPLING_SUSPENDED),
            bound_display: Some(display.0.clone()),
            compositor_output: None,
            granted_at: None,
            source_gate: Some(SourceGate::Mismatched {
                observed: "hdmi2".into(),
            }),
        };
        assert_eq!(
            sampler_status_fallback(Some(&gated_suspended)),
            Some(SampleFallbackTag::SourceMismatch),
        );

        let mismatch_actions = tick(
            &mut state,
            &snapshot_with(&display, "active", None),
            &HashMap::new(),
            &cfg,
            120,
            span,
            None,
            sampler_status_fallback(Some(&mismatched)),
            &HashMap::new(),
        );
        assert!(mismatch_actions.iter().any(|a| matches!(
            a,
            TrackerAction::UniformSelection {
                display: d,
                fallback: Some(SampleFallbackTag::SourceMismatch),
            } if d == &display
        )));
        let mismatch_span = mismatch_actions.iter().find_map(|a| match a {
            TrackerAction::Attribute {
                display: d,
                span: s,
                mode: WearAttributionMode::Uniform,
                ..
            } if d == &display => Some(*s),
            _ => None,
        });
        assert_eq!(mismatch_span, Some(span));
        assert!(mismatch_span.unwrap() > Duration::ZERO);
        let count_after_mismatch = state.ledgers[&display].sample_count;
        assert!(count_after_mismatch > 0);

        let unknown_actions = tick(
            &mut state,
            &snapshot_with(&display, "active", None),
            &HashMap::new(),
            &cfg,
            180,
            span,
            None,
            sampler_status_fallback(Some(&unknown)),
            &HashMap::new(),
        );
        assert!(unknown_actions.iter().any(|a| matches!(
            a,
            TrackerAction::UniformSelection {
                display: d,
                fallback: Some(SampleFallbackTag::SourceUnknown),
            } if d == &display
        )));
        let unknown_span = unknown_actions.iter().find_map(|a| match a {
            TrackerAction::Attribute {
                display: d,
                span: s,
                mode: WearAttributionMode::Uniform,
                ..
            } if d == &display => Some(*s),
            _ => None,
        });
        assert_eq!(unknown_span, Some(span));
        assert!(unknown_span.unwrap() > Duration::ZERO);
        assert!(state.ledgers[&display].sample_count > count_after_mismatch);

        // ── reasons survive a stale injected grid ──
        // A stale grid filters to (None, Stale); the source-gate tag wins via
        // `.or()` exactly as the shell combines them, so the tick still tags
        // source_mismatch — the missing grid is intentional, not the reason.
        let stale_grid = SampledGrid {
            grid: LumaGrid::new(vec![0.5; usize::from(LUMA_GRID_ROWS * LUMA_GRID_COLS)])
                .expect("16x9 sampled grid"),
            captured_at: Tick(
                Tick::now()
                    .0
                    .checked_sub(max_age + Duration::from_nanos(1))
                    .unwrap(),
            ),
            phase_at_capture: dormant_core::state_machine::Phase::Active,
        };
        let (no_sample, stale_fallback) =
            filter_sample_for_tick(Some(&stale_grid), Tick::now(), max_age);
        assert!(no_sample.is_none());
        assert_eq!(stale_fallback, Some(SampleFallbackTag::Stale));
        let combined = sampler_status_fallback(Some(&mismatched)).or(stale_fallback);
        assert_eq!(combined, Some(SampleFallbackTag::SourceMismatch));
        let stale_actions = tick(
            &mut state,
            &snapshot_with(&display, "active", None),
            &HashMap::new(),
            &cfg,
            240,
            span,
            None,
            combined,
            &HashMap::new(),
        );
        assert!(stale_actions.iter().any(|a| matches!(
            a,
            TrackerAction::UniformSelection {
                display: d,
                fallback: Some(SampleFallbackTag::SourceMismatch),
            } if d == &display
        )));
        assert!(stale_actions.iter().any(|a| matches!(
            a,
            TrackerAction::Attribute {
                display: d,
                mode: WearAttributionMode::Uniform,
                span,
                ..
            } if d == &display && *span > Duration::ZERO
        )));

        // ── ordered two-tick row: tick1 Unknown, tick2 Mismatched ──
        let mut row_state = TrackerState::default();
        row_state
            .ledgers
            .insert(display.clone(), fresh_ledger(&display, 0));
        let tick1 = tick(
            &mut row_state,
            &snapshot_with(&display, "active", None),
            &HashMap::new(),
            &cfg,
            300,
            span,
            None,
            sampler_status_fallback(Some(&unknown)),
            &HashMap::new(),
        );
        let tick1_uniform_idx = tick1.iter().position(|a| {
            matches!(
                a,
                TrackerAction::UniformSelection {
                    display: d,
                    fallback: Some(SampleFallbackTag::SourceUnknown),
                } if d == &display
            )
        });
        let tick1_attr_idx = tick1.iter().position(|a| {
            matches!(
                a,
                TrackerAction::Attribute {
                    display: d,
                    mode: WearAttributionMode::Uniform,
                    span,
                    ..
                } if d == &display && *span > Duration::ZERO
            )
        });
        assert!(tick1_uniform_idx.is_some());
        assert!(tick1_attr_idx.is_some());
        assert!(
            tick1_uniform_idx < tick1_attr_idx,
            "UniformSelection(source_unknown) precedes Attribute in tick1",
        );
        let count_after_tick1 = row_state.ledgers[&display].sample_count;

        let tick2 = tick(
            &mut row_state,
            &snapshot_with(&display, "active", None),
            &HashMap::new(),
            &cfg,
            360,
            span,
            None,
            sampler_status_fallback(Some(&mismatched)),
            &HashMap::new(),
        );
        let tick2_uniform_idx = tick2.iter().position(|a| {
            matches!(
                a,
                TrackerAction::UniformSelection {
                    display: d,
                    fallback: Some(SampleFallbackTag::SourceMismatch),
                } if d == &display
            )
        });
        let tick2_attr_idx = tick2.iter().position(|a| {
            matches!(
                a,
                TrackerAction::Attribute {
                    display: d,
                    mode: WearAttributionMode::Uniform,
                    span,
                    ..
                } if d == &display && *span > Duration::ZERO
            )
        });
        assert!(tick2_uniform_idx.is_some());
        assert!(tick2_attr_idx.is_some());
        assert!(
            tick2_uniform_idx < tick2_attr_idx,
            "UniformSelection(source_mismatch) precedes Attribute in tick2",
        );
        let count_after_tick2 = row_state.ledgers[&display].sample_count;
        assert_eq!(
            count_after_tick2 - count_after_tick1,
            1,
            "sample_count advances exactly once per tick",
        );
        assert_eq!(
            count_after_tick2, 2,
            "count advances twice across the two-tick row"
        );
    }

    #[test]
    fn sampled_grid_on_blanked_tick_emits_no_sampled_selection() {
        let display = DisplayId("mon".into());
        let mut state = TrackerState::default();
        state
            .ledgers
            .insert(display.clone(), fresh_ledger(&display, 0));
        let mut cfg = WearConfig::default();
        cfg.active_sampling.enabled = true;
        cfg.active_sampling.sampled_display = Some(display.0.clone());
        let sampled = SampledGrid {
            grid: LumaGrid::new(vec![0.5; usize::from(LUMA_GRID_ROWS * LUMA_GRID_COLS)])
                .expect("16x9 sampled grid"),
            captured_at: Tick::now(),
            phase_at_capture: dormant_core::state_machine::Phase::Active,
        };

        let actions = tick(
            &mut state,
            &snapshot_with(&display, "blanked", None),
            &HashMap::new(),
            &cfg,
            60,
            Duration::from_secs(60),
            Some(&sampled),
            None,
            &HashMap::new(),
        );

        assert!(!actions.iter().any(|action| matches!(
            action,
            TrackerAction::SampledSelection { display: selected, .. } if selected == &display
        )));
    }

    #[test]
    fn filter_sample_for_tick_keeps_exactly_two_intervals_old_sample() {
        let boundary = Tick::now();
        let max_age = Duration::from_secs(120);
        let sample = SampledGrid {
            grid: LumaGrid::new(vec![0.5; 9 * 16]).unwrap(),
            captured_at: Tick(boundary.0.checked_sub(max_age).unwrap()),
            phase_at_capture: dormant_core::state_machine::Phase::Active,
        };

        let (fresh, fallback) = filter_sample_for_tick(Some(&sample), boundary, max_age);

        assert!(fresh.is_some());
        assert!(fallback.is_none());
    }

    #[test]
    fn filter_sample_for_tick_marks_older_than_two_intervals_stale() {
        let boundary = Tick::now();
        let max_age = Duration::from_secs(120);
        let sample = SampledGrid {
            grid: LumaGrid::new(vec![0.5; 9 * 16]).unwrap(),
            captured_at: Tick(
                boundary
                    .0
                    .checked_sub(max_age + Duration::from_nanos(1))
                    .unwrap(),
            ),
            phase_at_capture: dormant_core::state_machine::Phase::Active,
        };

        let (fresh, fallback) = filter_sample_for_tick(Some(&sample), boundary, max_age);

        assert!(fresh.is_none());
        assert_eq!(fallback, Some(SampleFallbackTag::Stale));
    }

    #[test]
    fn phase_recheck_discards_active_capture_outside_active_or_grace_without_stage() {
        let boundary = Tick::now();
        let sample = SampledGrid {
            grid: LumaGrid::new(vec![0.5; 9 * 16]).unwrap(),
            captured_at: boundary,
            phase_at_capture: dormant_core::state_machine::Phase::Active,
        };

        for phase in ["blanked", "staged", "waking"] {
            assert!(matches!(
                select_sample_for_attribution(phase, None, Some(&sample), None),
                AttributionSelection::Uniform(_)
            ));
        }
        assert!(matches!(
            select_sample_for_attribution(
                "active",
                Some(&StageInfo {
                    idx: 0,
                    kind: StageKind::RenderScreensaver,
                }),
                Some(&sample),
                None,
            ),
            AttributionSelection::Uniform(_)
        ));
    }

    #[test]
    fn sampled_missing_suspended_state_routes_uniform_with_sampler_literal() {
        let display = DisplayId("mon".into());
        let mut state = TrackerState::default();
        state
            .ledgers
            .insert(display.clone(), fresh_ledger(&display, 0));
        let mut cfg = WearConfig::default();
        cfg.active_sampling.enabled = true;
        cfg.active_sampling.sampled_display = Some(display.0.clone());
        let actions = tick(
            &mut state,
            &snapshot_with(&display, "active", None),
            &HashMap::new(),
            &cfg,
            60,
            Duration::from_secs(60),
            None,
            Some(SampleFallbackTag::Missing),
            &HashMap::new(),
        );

        assert!(actions.iter().any(|action| matches!(
            action,
            TrackerAction::UniformSelection {
                display: selected,
                fallback: Some(SampleFallbackTag::Missing),
            } if selected == &display
        )));
        assert_eq!(
            crate::active_sampler::WEAR_SAMPLING_SUSPENDED,
            "wear_sampling_suspended"
        );
    }

    // ── T7 fix M2: per-display native brightness scale ───────────────────────

    #[test]
    fn native_max_for_samsung_tizen_is_50() {
        assert_eq!(native_max_for(&["samsung-tizen".to_string()]), 50);
        assert_eq!(
            native_max_for(&["command".to_string(), "samsung-tizen".to_string()]),
            50,
            "samsung-tizen anywhere in the controller list selects the 0..=50 scale"
        );
    }

    #[test]
    fn native_max_for_non_samsung_is_100() {
        assert_eq!(native_max_for(&["ddcci".to_string()]), 100);
        assert_eq!(native_max_for(&["command".to_string()]), 100);
        assert_eq!(native_max_for(&[]), 100);
    }

    /// T7 review priority adjudication B (RED-first without the fix): a
    /// samsung-shaped display (`native_max=50`) reading `backlight=25` must
    /// attribute norm 0.5 — spec §3's own worked example
    /// (`brightness_norm(&samsung, 50, 0.5)` for a sample of 25 → 0.5).
    /// Before the fix, every controller used the hardcoded DDC/CI 100-scale,
    /// which would have read this as `25/100 = 0.25` — systematically
    /// halving every Samsung panel's attributed wear.
    #[test]
    fn samsung_shaped_display_attributes_half_scale_correctly() {
        let display = DisplayId("tv".into());
        let mut state = TrackerState::default();
        state
            .ledgers
            .insert(display.clone(), fresh_ledger(&display, 0));
        state.native_max.insert(display.clone(), 50);
        let snapshot = snapshot_with(&display, "active", None);
        let mut samples = HashMap::new();
        samples.insert(
            display.clone(),
            Some(PanelState {
                power: None,
                brightness: Some(25),
            }),
        );
        let cfg = WearConfig::default();
        let actions = tick(
            &mut state,
            &snapshot,
            &samples,
            &cfg,
            1_000_060,
            Duration::from_secs(60),
            None,
            None,
            &HashMap::new(),
        );
        let (_, norm) = find_attribute(&actions, &display).expect("Attribute action");
        assert!(
            (norm - 0.5).abs() < 1e-9,
            "samsung native_max=50 must normalize 25 -> 0.5, got {norm}"
        );
    }

    /// `ensure_ledgers_loaded` must derive `native_max` from the display's
    /// configured `controllers` list, not just accept an externally-poked
    /// `TrackerState` field (the test above pins `tick`'s consumption in
    /// isolation; this one pins the wiring that populates it).
    #[test]
    fn ensure_ledgers_loaded_derives_samsung_native_max_from_controllers() {
        let dir = tempfile::tempdir().unwrap();
        let display = DisplayId("tv".into());
        let mut cfg = minimal_config();
        cfg.displays.insert(
            "tv".to_string(),
            display_config_with_controllers(&["samsung-tizen"]),
        );

        let mut state = TrackerState::default();
        let executors = fake_executors(&[(&display, None)]);
        ensure_ledgers_loaded(
            &mut state,
            &cfg,
            &executors,
            dir.path(),
            0,
            &ObservationHub::new(1),
        );

        assert_eq!(state.native_max.get(&display).copied(), Some(50));
    }

    #[test]
    fn cadence_slot_reaches_tracker_and_migrates_legacy_binding_identity() {
        let dir = tempfile::tempdir().unwrap();
        let display = DisplayId("mon".into());
        let legacy = WearLedger::new(
            WearIdentity {
                key: "mon".to_owned(),
                display_name: "mon".to_owned(),
                config_display_id: None,
            },
            PanelType::Unknown,
            9,
            16,
            0,
        );
        persist_ledger(dir.path(), "mon", &legacy).expect("legacy ledger persists");

        let mut cfg = minimal_config();
        cfg.wear.active_sampling.enabled = true;
        cfg.wear.active_sampling.sampled_display = Some(display.0.clone());
        let executors = fake_executors(&[(&display, None)]);
        let mut state = TrackerState::default();
        ensure_ledgers_loaded(
            &mut state,
            &cfg,
            &executors,
            dir.path(),
            60,
            &ObservationHub::new(1),
        );

        let latest = crate::active_sampler::new_latest_grids();
        let captured_at = Tick::now();
        let sample = SampledGrid {
            grid: LumaGrid::new(vec![0.5; usize::from(LUMA_GRID_ROWS * LUMA_GRID_COLS)])
                .expect("16x9 sampled grid"),
            captured_at,
            phase_at_capture: dormant_core::state_machine::Phase::Active,
        };
        latest
            .write()
            .expect("latest-grid lock")
            .insert(display.clone(), sample.clone());
        let selected = latest
            .read()
            .expect("latest-grid lock")
            .get(&display)
            .cloned();
        let (fresh, fallback) = filter_sample_for_tick(
            selected.as_ref(),
            captured_at,
            cfg.wear.sample_interval.saturating_mul(2),
        );
        let actions = tick(
            &mut state,
            &snapshot_with(&display, "active", None),
            &HashMap::new(),
            &cfg.wear,
            60,
            Duration::from_secs(60),
            fresh,
            fallback,
            &HashMap::new(),
        );

        assert!(actions.iter().any(|action| matches!(
            action,
            TrackerAction::SampledSelection { display: selected_display, sample: selected_sample }
                if selected_display == &display && selected_sample == &sample
        )));
        assert!(actions.iter().any(|action| matches!(
            action,
            TrackerAction::Attribute {
                display: attributed,
                mode: WearAttributionMode::Sampled,
                ..
            } if attributed == &display
        )));
        assert_eq!(
            state.ledgers[&display]
                .identity
                .config_display_id
                .as_deref(),
            Some("mon"),
            "the API joins streaming status through the migrated config identity"
        );
    }

    #[test]
    fn tracker_records_unix_time_for_ledger_timestamps() {
        fn system_epoch_seconds() -> u64 {
            std::time::UNIX_EPOCH.elapsed().unwrap().as_secs()
        }

        let before = system_epoch_seconds();
        let actual = now_epoch_s();
        let after = system_epoch_seconds();
        assert!(
            (before.min(after)..=before.max(after)).contains(&actual),
            "ledger timestamps must use the current Unix time, got {actual}"
        );
    }

    /// The tracker persists through the injected state directory.
    #[tokio::test]
    async fn tracker_persists_to_injected_dir() {
        let injected_dir = tempfile::tempdir().unwrap();

        let display = DisplayId("mon".into());
        let mut cfg = minimal_config();
        cfg.wear.enabled = true;
        cfg.wear.sample_interval = Duration::from_millis(5);
        cfg.displays.insert(
            "mon".to_string(),
            display_config_with_controllers(&["command"]),
        );
        let (_config_tx, config_rx) = watch::channel(Arc::new(cfg));
        let executors = fake_executors(&[(&display, None)]);
        let (_executors_tx, executors_rx) = watch::channel(Arc::new(executors));
        let (ctl_tx, mut ctl_rx) = mpsc::channel(8);
        let sampler_statuses = crate::active_sampler::new_sampler_statuses();
        let wear_handle: WearHandle = Arc::new(std::sync::RwLock::new(HashMap::new()));
        let cancel = CancellationToken::new();

        // Minimal `Snapshot` responder standing in for the real engine —
        // just enough to let `ensure_ledgers_loaded`/`tick` run for the one
        // configured display on every tick.
        let responder_display = display.clone();
        let responder = tokio::spawn(async move {
            while let Some(msg) = ctl_rx.recv().await {
                if let ControlMsg::Snapshot(tx) = msg {
                    let _ = tx.send(snapshot_with(&responder_display, "active", None));
                }
            }
        });

        let join = spawn(WearTrackerDeps {
            config_rx,
            ctl_tx,
            executors_rx,
            handle: wear_handle,
            latest_grids: crate::active_sampler::new_latest_grids(),
            sampler_statuses,
            #[cfg(feature = "render")]
            heat_snapshots: Arc::new(std::sync::RwLock::new(HashMap::new())),
            cancel: cancel.clone(),
            dir: injected_dir.path().to_path_buf(),
            observations: ObservationHub::new(1),
            #[cfg(feature = "render")]
            item_journal: Arc::new(std::sync::Mutex::new(HashMap::new())),
        });

        let expected_file = injected_dir
            .path()
            .join(format!("wear-{}.json", ledger_identity_key("mon")));
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !expected_file.exists() && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), join).await;
        responder.abort();

        assert!(
            expected_file.exists(),
            "ledger must persist under the WearTrackerDeps::dir injected at spawn ({}) — it \
             never appeared",
            injected_dir.path().display()
        );
    }

    #[test]
    fn final_flush_persists_resolved_keys_and_leaves_readonly_ledgers_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let writable = DisplayId("mon".into());
        let readonly = DisplayId("future".into());
        let mut state = TrackerState::default();
        state.storage_key.insert(writable.clone(), "id-41".into());
        state.storage_key.insert(readonly.clone(), "id-42".into());
        let mut ledger = fresh_ledger(&writable, 0);
        ledger.identity.key = "id-41".into();
        ledger.attribute_uniform(Duration::from_secs(3600), 0.5);
        state.ledgers.insert(writable, ledger);
        state
            .ledgers
            .insert(readonly.clone(), fresh_ledger(&readonly, 0));
        state.persist_readonly.insert(readonly);
        let readonly_path = dir.path().join("wear-id-42.json");
        std::fs::write(&readonly_path, "future ledger").unwrap();

        persist_all_dirty(&state, dir.path());

        let saved = std::fs::read_to_string(dir.path().join("wear-id-41.json"))
            .expect("final flush must save the writable ledger under its resolved key");
        let ledger: WearLedger = serde_json::from_str(&saved).unwrap();
        assert_eq!(ledger.total_on_hours, 0.5);
        assert_eq!(
            std::fs::read_to_string(readonly_path).unwrap(),
            "future ledger"
        );
    }

    // ── T7 fix M1: ledger identity = panel identity, not config key ──────────

    /// T7 review priority adjudication A (RED-first without the fix): when
    /// the controller chain reports a panel-derived identity,
    /// `ensure_ledgers_loaded` must key the ledger — and the actual on-disk
    /// filename, via the real `apply_actions` persist path — on THAT
    /// identity, not the sanitized config display key. Before the fix
    /// `identity.key` was always `sanitize_identity_key(&display_id.0)`,
    /// which is the entire bug M1 exists to fix.
    #[tokio::test]
    async fn ledger_filename_and_identity_prefer_panel_identity_over_config_key() {
        let dir = tempfile::tempdir().unwrap();
        let display = DisplayId("mon".into());
        let cfg = minimal_config();
        let panel_ident = "ddc:AOC:AG326UZD:XK2R9JA000013";
        let executors = fake_executors(&[(&display, Some(panel_ident))]);

        let mut state = TrackerState::default();
        ensure_ledgers_loaded(
            &mut state,
            &cfg,
            &executors,
            dir.path(),
            0,
            &ObservationHub::new(1),
        );

        let expected_key = ledger_identity_key(panel_ident);
        assert_eq!(
            state.storage_key.get(&display).cloned(),
            Some(expected_key.clone())
        );
        let ledger = state.ledgers.get(&display).unwrap();
        assert_eq!(ledger.identity.key, expected_key);
        assert_ne!(
            ledger.identity.key,
            sanitize_identity_key(&display.0),
            "must NOT use the config key when a panel identity is available"
        );
        // display_name stays the operator-facing config label (spec §3:
        // "NOT part of the identity key for ddcci/samsung").
        assert_eq!(ledger.identity.display_name, "mon");

        // Drive the REAL shell persist path (not a re-implementation of the
        // key logic) and check the actual file on disk.
        let (ctl_tx, mut ctl_rx) = mpsc::channel(8);
        tokio::spawn(async move { while ctl_rx.recv().await.is_some() {} });
        let actions = vec![TrackerAction::Persist {
            display: display.clone(),
        }];
        apply_actions(&mut state, actions, &executors, &ctl_tx, dir.path()).await;

        let expected_path = dir.path().join(format!("wear-{expected_key}.json"));
        assert!(
            expected_path.exists(),
            "ledger file must be named from the panel identity, not the config key"
        );
        assert!(
            !dir.path().join("wear-mon.json").exists(),
            "must NOT also write a config-key-named file"
        );
    }

    /// Regression pin: controllers with no panel-derived identity
    /// (`command`, `kwin-dpms`, `ha-passthrough`) correctly fall back to
    /// the sanitized config key — the pre-fix behavior for THIS case was
    /// already right; M1 only changes the ddcci/samsung path.
    #[test]
    fn ensure_ledgers_loaded_falls_back_to_config_key_when_no_panel_identity() {
        let dir = tempfile::tempdir().unwrap();
        let display = DisplayId("mon".into());
        let cfg = minimal_config();
        let executors = fake_executors(&[(&display, None)]);

        let mut state = TrackerState::default();
        ensure_ledgers_loaded(
            &mut state,
            &cfg,
            &executors,
            dir.path(),
            0,
            &ObservationHub::new(1),
        );

        let expected_key = ledger_identity_key(&display.0);
        assert_eq!(
            state.storage_key.get(&display).cloned(),
            Some(expected_key.clone())
        );
        assert_eq!(
            state.ledgers.get(&display).unwrap().identity.key,
            expected_key
        );
    }

    #[test]
    fn edid_adopts_config_history_once() {
        let dir = tempfile::tempdir().unwrap();
        let display = DisplayId("mon".into());
        let cfg = minimal_config();
        let mut source = fresh_ledger(&display, 100);
        source.attribute_uniform(Duration::from_secs(3600), 1.0);
        persist_ledger(dir.path(), &ledger_identity_key("mon"), &source).unwrap();
        let sink: Arc<dyn CommandSink> = Arc::new(FakeCommandSink {
            identity: Some("i2c-dev:22800 AOC AG326UZD".into()),
            wear: Some("AOC:AG326UZD:serial".into()),
        });
        let executors = HashMap::from([(display.clone(), sink)]);
        let mut state = TrackerState::default();
        ensure_ledgers_loaded(
            &mut state,
            &cfg,
            &executors,
            dir.path(),
            200,
            &ObservationHub::new(1),
        );
        assert_eq!(
            state.ledgers[&display].total_on_hours, 1.0,
            "config history must be adopted"
        );
        let key = ledger_identity_key("AOC:AG326UZD:serial");
        let path = dir.path().join(format!("wear-{key}.json"));
        let bytes = std::fs::read(&path).unwrap();
        assert!(
            dir.path()
                .join(format!("wear-{}.json.migrated", ledger_identity_key("mon")))
                .exists()
        );
        ensure_ledgers_loaded(
            &mut TrackerState::default(),
            &cfg,
            &executors,
            dir.path(),
            300,
            &ObservationHub::new(1),
        );
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }

    fn adoption_fixture(key: &str, hours: f64, samples: u64) -> WearLedger {
        let mut ledger = fresh_ledger(&DisplayId(key.into()), 100);
        ledger
            .cells
            .fill(dormant_core::wear::WearCell { wear_hours: hours });
        ledger.total_on_hours = hours;
        ledger.sample_count = samples;
        ledger
    }

    #[test]
    fn edid_existing_ledger_adds_config_history() {
        let dir = tempfile::tempdir().unwrap();
        let display = DisplayId("mon".into());
        let cfg = minimal_config();
        let edid = "AOC:AG326UZD:serial";
        let key = ledger_identity_key(edid);
        persist_ledger(dir.path(), &key, &adoption_fixture(&key, 127.5, 179_447)).unwrap();
        persist_ledger(
            dir.path(),
            &ledger_identity_key("mon"),
            &adoption_fixture("mon", 9.0, 15_121),
        )
        .unwrap();
        let sink: Arc<dyn CommandSink> = Arc::new(FakeCommandSink {
            identity: Some("i2c-dev:22800 AOC AG326UZD".into()),
            wear: Some(edid.into()),
        });
        let executors = HashMap::from([(display.clone(), sink)]);
        let mut state = TrackerState::default();
        ensure_ledgers_loaded(
            &mut state,
            &cfg,
            &executors,
            dir.path(),
            200,
            &ObservationHub::new(1),
        );
        assert_eq!(state.ledgers[&display].total_on_hours, 136.5);
        assert_eq!(state.ledgers[&display].sample_count, 194_568);
        let persisted: WearLedger = serde_json::from_slice(
            &std::fs::read(dir.path().join(format!("wear-{key}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(persisted.total_on_hours, 136.5);
    }

    #[test]
    fn serial_less_identity_keeps_bus_history_and_config_source_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let display = DisplayId("mon".into());
        let cfg = minimal_config();
        let bus = "i2c-dev:22800 AOC AG326UZD";
        let bus_key = ledger_identity_key(bus);
        persist_ledger(dir.path(), &bus_key, &adoption_fixture(bus, 9.0, 15_121)).unwrap();
        persist_ledger(
            dir.path(),
            &ledger_identity_key("mon"),
            &adoption_fixture("mon", 61.7, 14_545),
        )
        .unwrap();
        let sink: Arc<dyn CommandSink> = Arc::new(FakeCommandSink {
            identity: Some(bus.into()),
            wear: None,
        });
        let executors = HashMap::from([(display.clone(), sink)]);
        let mut state = TrackerState::default();
        ensure_ledgers_loaded(
            &mut state,
            &cfg,
            &executors,
            dir.path(),
            200,
            &ObservationHub::new(1),
        );
        assert_eq!(state.storage_key[&display], bus_key);
        assert_eq!(state.ledgers[&display].total_on_hours, 9.0);
        let source = dir
            .path()
            .join(format!("wear-{}.json", ledger_identity_key("mon")));
        assert!(source.exists());
        assert!(!source.with_extension("json.migrated").exists());
    }

    #[test]
    fn edid_adopts_current_bus_and_config_but_not_another_bus() {
        let dir = tempfile::tempdir().unwrap();
        let display = DisplayId("mon".into());
        let cfg = minimal_config();
        let bus = "i2c-dev:22800 AOC AG326UZD";
        let other = "i2c-dev:22786 AOC AG326UZD";
        let edid = "AOC:AG326UZD:XK2R9JA000013";
        for (identity, hours, samples) in [
            (bus, 9.0, 15_121),
            ("mon", 61.7, 14_545),
            (other, 127.5, 179_447),
        ] {
            persist_ledger(
                dir.path(),
                &ledger_identity_key(identity),
                &adoption_fixture(identity, hours, samples),
            )
            .unwrap();
        }
        let other_path = dir
            .path()
            .join(format!("wear-{}.json", ledger_identity_key(other)));
        let other_bytes = std::fs::read(&other_path).unwrap();
        let sink: Arc<dyn CommandSink> = Arc::new(FakeCommandSink {
            identity: Some(bus.into()),
            wear: Some(edid.into()),
        });
        let executors = HashMap::from([(display.clone(), sink)]);
        let mut state = TrackerState::default();
        ensure_ledgers_loaded(
            &mut state,
            &cfg,
            &executors,
            dir.path(),
            200,
            &ObservationHub::new(1),
        );
        let ledger = &state.ledgers[&display];
        assert_eq!(ledger.total_on_hours, 70.7);
        assert_eq!(ledger.sample_count, 29_666);
        assert!(ledger.cells.iter().all(|c| c.wear_hours == 70.7));
        assert!(!state.pending_seed.contains(&display));
        for identity in [bus, "mon"] {
            let path = dir
                .path()
                .join(format!("wear-{}.json", ledger_identity_key(identity)));
            assert!(!path.exists());
            assert!(path.with_extension("json.migrated").exists());
        }
        assert_eq!(std::fs::read(other_path).unwrap(), other_bytes);
        let path = dir
            .path()
            .join(format!("wear-{}.json", ledger_identity_key(edid)));
        let bytes = std::fs::read(&path).unwrap();
        ensure_ledgers_loaded(
            &mut TrackerState::default(),
            &cfg,
            &executors,
            dir.path(),
            300,
            &ObservationHub::new(1),
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn adoption_preserves_existing_history_and_survives_interrupted_rename() {
        let dir = tempfile::tempdir().unwrap();
        let key = ledger_identity_key("AOC:AG326UZD:serial");
        let mut result = LoadResult {
            ledger: adoption_fixture(&key, 127.5, 179_447),
            needs_seed: false,
            persist_readonly: false,
        };
        let source_key = ledger_identity_key("mon");
        let source_path = dir.path().join(format!("wear-{source_key}.json"));
        persist_ledger(
            dir.path(),
            &source_key,
            &adoption_fixture("mon", 9.0, 15_121),
        )
        .unwrap();
        // An existing backup prevents the rename, as can a crash after the write.
        std::fs::write(source_path.with_extension("json.migrated"), b"older backup").unwrap();
        adopt_panel_ledgers(dir.path(), &key, &["mon".into()], &mut result);
        assert_eq!(result.ledger.total_on_hours, 136.5);
        assert_eq!(result.ledger.sample_count, 194_568);
        assert!(source_path.exists());
        let path = dir.path().join(format!("wear-{key}.json"));
        let bytes = std::fs::read(&path).unwrap();
        result.ledger = serde_json::from_slice(&bytes).unwrap();
        adopt_panel_ledgers(dir.path(), &key, &["mon".into()], &mut result);
        assert_eq!(
            result.ledger.total_on_hours, 136.5,
            "committed source must not be added twice"
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        std::fs::remove_file(source_path.with_extension("json.migrated")).unwrap();
        adopt_panel_ledgers(dir.path(), &key, &["mon".into()], &mut result);
        assert!(
            !source_path.exists(),
            "a committed source rename must be retried when possible"
        );
        assert!(source_path.with_extension("json.migrated").exists());
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn adoption_failed_write_leaves_sources_unrenamed() {
        let dir = tempfile::tempdir().unwrap();
        let key = ledger_identity_key("AOC:AG326UZD:serial");
        let mut result = LoadResult {
            ledger: adoption_fixture(&key, 127.5, 179_447),
            needs_seed: false,
            persist_readonly: false,
        };
        let before = result.ledger.clone();
        persist_ledger(
            dir.path(),
            &ledger_identity_key("mon"),
            &adoption_fixture("mon", 9.0, 15_121),
        )
        .unwrap();
        let source_path = dir
            .path()
            .join(format!("wear-{}.json", ledger_identity_key("mon")));
        let bytes = std::fs::read(&source_path).unwrap();
        std::fs::create_dir(dir.path().join(format!("wear-{key}.json"))).unwrap();
        adopt_panel_ledgers(dir.path(), &key, &["mon".into()], &mut result);
        assert!(
            source_path.exists(),
            "a failed merged write must not rename the source"
        );
        assert_eq!(std::fs::read(&source_path).unwrap(), bytes);
        assert!(!source_path.with_extension("json.migrated").exists());
        assert_eq!(result.ledger, before);
    }

    #[test]
    fn adoption_warns_for_unreadable_sources_but_not_missing_sources() {
        let dir = tempfile::tempdir().unwrap();
        let key = ledger_identity_key("panel");
        let mut result = LoadResult {
            ledger: adoption_fixture(&key, 4.0, 1),
            needs_seed: false,
            persist_readonly: false,
        };
        let sources = ["mon".into()];
        let missing =
            capture_tracing(|| adopt_panel_ledgers(dir.path(), &key, &sources, &mut result));
        assert!(
            !missing.contains("wear_ledger_adoption_failed"),
            "a missing source is not an adoption failure"
        );

        let source = dir
            .path()
            .join(format!("wear-{}.json", ledger_identity_key("mon")));
        std::fs::create_dir(source).unwrap();
        let unreadable =
            capture_tracing(|| adopt_panel_ledgers(dir.path(), &key, &sources, &mut result));
        assert!(
            unreadable.contains("wear_ledger_adoption_failed"),
            "an unreadable source must report an adoption failure"
        );
    }

    #[test]
    fn adoption_accepts_new_config_history_after_a_later_unresolved_start() {
        let dir = tempfile::tempdir().unwrap();
        let key = ledger_identity_key("AOC:AG326UZD:serial");
        let mut result = LoadResult {
            ledger: adoption_fixture(&key, 127.5, 179_447),
            needs_seed: false,
            persist_readonly: false,
        };
        for (hours, baseline) in [(9.0, 100), (12.0, 200)] {
            let mut source = adoption_fixture("mon", hours, 15_121);
            source.advisory_baseline_epoch_s = baseline;
            persist_ledger(dir.path(), &ledger_identity_key("mon"), &source).unwrap();
            adopt_panel_ledgers(dir.path(), &key, &["mon".into()], &mut result);
        }
        assert_eq!(
            result.ledger.total_on_hours, 148.5,
            "a new source snapshot must not be mistaken for the old adopted snapshot"
        );
    }

    #[test]
    fn adoption_refuses_changed_history_from_an_already_adopted_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let key = ledger_identity_key("AOC:AG326UZD:serial");
        let mut result = LoadResult {
            ledger: adoption_fixture(&key, 127.5, 179_447),
            needs_seed: false,
            persist_readonly: false,
        };
        let source_key = ledger_identity_key("mon");
        let source_path = dir.path().join(format!("wear-{source_key}.json"));
        std::fs::write(source_path.with_extension("json.migrated"), b"older backup").unwrap();
        persist_ledger(
            dir.path(),
            &source_key,
            &adoption_fixture("mon", 9.0, 15_121),
        )
        .unwrap();
        adopt_panel_ledgers(dir.path(), &key, &["mon".into()], &mut result);
        let path = dir.path().join(format!("wear-{key}.json"));
        let dest_bytes = std::fs::read(&path).unwrap();
        result.ledger = serde_json::from_slice(&dest_bytes).unwrap();
        persist_ledger(
            dir.path(),
            &source_key,
            &adoption_fixture("mon", 12.0, 20_000),
        )
        .unwrap();
        let source_bytes = std::fs::read(&source_path).unwrap();
        let logs =
            capture_tracing(|| adopt_panel_ledgers(dir.path(), &key, &["mon".into()], &mut result));
        assert_eq!(
            result.ledger.total_on_hours, 136.5,
            "changed history with an adopted baseline must not duplicate its old prefix"
        );
        assert_eq!(std::fs::read(&path).unwrap(), dest_bytes);
        assert_eq!(std::fs::read(&source_path).unwrap(), source_bytes);
        assert!(logs.contains("WARN"));
        assert!(logs.contains("manual merge required"));
        assert!(logs.contains(source_path.to_str().unwrap()));
    }

    #[test]
    fn adoption_does_not_add_a_stale_legacy_alias_on_restart() {
        let dir = tempfile::tempdir().unwrap();
        let key = ledger_identity_key("AOC:AG326UZD:serial");
        let mut result = LoadResult {
            ledger: adoption_fixture(&key, 127.5, 179_447),
            needs_seed: false,
            persist_readonly: false,
        };
        persist_ledger(
            dir.path(),
            &ledger_identity_key("mon"),
            &adoption_fixture("mon", 9.0, 15_121),
        )
        .unwrap();
        let legacy = dir.path().join("wear-mon.json");
        std::fs::write(
            &legacy,
            serde_json::to_vec(&adoption_fixture("mon", 3.0, 100)).unwrap(),
        )
        .unwrap();
        adopt_panel_ledgers(dir.path(), &key, &["mon".into()], &mut result);
        let path = dir.path().join(format!("wear-{key}.json"));
        let bytes = std::fs::read(&path).unwrap();
        result.ledger = serde_json::from_slice(&bytes).unwrap();
        adopt_panel_ledgers(dir.path(), &key, &["mon".into()], &mut result);
        assert_eq!(
            result.ledger.total_on_hours, 136.5,
            "legacy alias must not add duplicated older history"
        );
        assert!(!legacy.exists());
        assert!(legacy.with_extension("json.migrated").exists());
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn adoption_accepts_legacy_names_and_refuses_mismatches() {
        for source_identity in ["mon", "i2c-dev:22800 AOC AG326UZD"] {
            for mismatch in [0, 1, 2] {
                let dir = tempfile::tempdir().unwrap();
                let key = ledger_identity_key("AOC:AG326UZD:serial");
                let mut result = LoadResult {
                    ledger: adoption_fixture(&key, 127.5, 179_447),
                    needs_seed: false,
                    persist_readonly: false,
                };
                let before = result.ledger.clone();
                let mut source = adoption_fixture(source_identity, 9.0, 15_121);
                if mismatch == 1 {
                    source.schema_version += 1;
                }
                if mismatch == 2 {
                    source.grid_rows += 1;
                }
                let path = dir.path().join(format!(
                    "wear-{}.json",
                    sanitize_identity_key(source_identity)
                ));
                std::fs::write(&path, serde_json::to_vec(&source).unwrap()).unwrap();
                adopt_panel_ledgers(dir.path(), &key, &[source_identity.into()], &mut result);
                if mismatch == 0 {
                    assert_eq!(result.ledger.total_on_hours, 136.5);
                    assert!(path.with_extension("json.migrated").exists());
                } else {
                    assert_eq!(result.ledger, before);
                    assert!(path.exists());
                    assert!(!path.with_extension("json.migrated").exists());
                }
            }
        }
    }

    /// The property M1 exists for (spec §3): the SAME physical panel
    /// identity must resolve to the SAME storage key regardless of which
    /// config display id names it — so renaming `[displays.mon]` to
    /// `[displays.monitor2]` (simulated here as two independent
    /// `TrackerState`s, matching a daemon restart after the rename) does
    /// NOT orphan the existing ledger.
    #[test]
    fn panel_identity_survives_config_display_rename() {
        let dir = tempfile::tempdir().unwrap();
        let old_id = DisplayId("mon".into());
        let new_id = DisplayId("monitor2".into());
        let cfg = minimal_config();
        let panel_ident = "ddc:AOC:AG326UZD:XK2R9JA000013";

        let mut state_before = TrackerState::default();
        let executors_before = fake_executors(&[(&old_id, Some(panel_ident))]);
        ensure_ledgers_loaded(
            &mut state_before,
            &cfg,
            &executors_before,
            dir.path(),
            0,
            &ObservationHub::new(1),
        );
        let key_before = state_before.storage_key.get(&old_id).cloned().unwrap();

        let mut state_after = TrackerState::default();
        let executors_after = fake_executors(&[(&new_id, Some(panel_ident))]);
        ensure_ledgers_loaded(
            &mut state_after,
            &cfg,
            &executors_after,
            dir.path(),
            0,
            &ObservationHub::new(1),
        );
        let key_after = state_after.storage_key.get(&new_id).cloned().unwrap();

        assert_eq!(
            key_before, key_after,
            "the same physical panel must resolve to the SAME storage key \
             across a config display rename"
        );
    }

    #[test]
    fn staged_screensaver_attributes_each_cell_from_current_item_luma() {
        let display = DisplayId("mon".into());
        let mut state = TrackerState::default();
        state
            .ledgers
            .insert(display.clone(), fresh_ledger(&display, 0));
        let snapshot = snapshot_with(
            &display,
            "staged",
            Some(StageInfo {
                idx: 0,
                kind: StageKind::RenderScreensaver,
            }),
        );
        let samples = HashMap::new();
        let cfg = WearConfig::default();
        let luma = dormant_core::spatial_grid::LumaGrid::new(vec![1.0; 9 * 16]).unwrap();
        let exposures = HashMap::from([(
            display.clone(),
            vec![ScreensaverExposureSlice {
                span: Duration::from_secs(60),
                luma: ScreensaverExposureLuma::Item(Some(luma)),
            }],
        )]);
        let actions = tick(
            &mut state,
            &snapshot,
            &samples,
            &cfg,
            1_000_060,
            Duration::from_secs(60),
            None,
            None,
            &exposures,
        );
        let (span, norm) = find_attribute(&actions, &display).expect("Attribute action");
        assert_eq!(span, Duration::from_secs(60));
        assert!((norm - cfg.screensaver_factor).abs() < 1e-9);
        assert!(
            state.ledgers[&display]
                .cells
                .iter()
                .all(|cell| (cell.wear_hours - cfg.screensaver_factor / 60.0).abs() < 1e-12)
        );
    }

    #[test]
    fn screensaver_uses_exposure_duration_but_active_uses_the_tick_duration() {
        let display = DisplayId("mon".into());
        let mut state = TrackerState::default();
        state
            .ledgers
            .insert(display.clone(), fresh_ledger(&display, 0));
        let cfg = WearConfig::default();
        let exposures = HashMap::from([(
            display.clone(),
            vec![ScreensaverExposureSlice {
                span: Duration::from_secs(60),
                luma: ScreensaverExposureLuma::Item(None),
            }],
        )]);
        let screensaver = Some(StageInfo {
            idx: 0,
            kind: StageKind::RenderScreensaver,
        });

        for (phase, stage, expected_seconds) in [("staged", screensaver, 60), ("active", None, 30)]
        {
            let actions = tick(
                &mut state,
                &snapshot_with(&display, phase, stage),
                &HashMap::new(),
                &cfg,
                60,
                Duration::from_secs(30),
                None,
                None,
                &exposures,
            );
            assert_eq!(
                find_attribute(&actions, &display).map(|(span, _)| span.as_secs()),
                Some(expected_seconds),
                "{phase} must use its own elapsed-time source"
            );
        }
    }

    #[test]
    fn staged_screensaver_uses_monotonic_window_when_wall_clock_diverges() {
        let display = DisplayId("mon".into());
        let mut ledger = fresh_ledger(&display, 0);
        ledger.last_sample_at_epoch_s = Some(1_000_000);
        let mut state = TrackerState::default();
        state.ledgers.insert(display.clone(), ledger);
        let snapshot = snapshot_with(
            &display,
            "staged",
            Some(StageInfo {
                idx: 0,
                kind: StageKind::RenderScreensaver,
            }),
        );
        let cfg = WearConfig::default();
        let exposures = HashMap::from([(
            display.clone(),
            vec![ScreensaverExposureSlice {
                span: Duration::from_secs(60),
                luma: ScreensaverExposureLuma::Item(LumaGrid::new(vec![1.0; 9 * 16])),
            }],
        )]);

        // The injected wall clock advanced by two minutes, while the
        // monotonic exposure window contains only one minute.
        let _ = tick(
            &mut state,
            &snapshot,
            &HashMap::new(),
            &cfg,
            1_000_120,
            Duration::from_secs(60),
            None,
            None,
            &exposures,
        );
        assert!(
            (state.ledgers[&display].cells[0].wear_hours - cfg.screensaver_factor / 60.0).abs()
                < 1e-12
        );
    }

    #[test]
    fn staged_screensaver_splits_one_tick_across_every_item_transition() {
        let display = DisplayId("mon".into());
        let mut state = TrackerState::default();
        state
            .ledgers
            .insert(display.clone(), fresh_ledger(&display, 0));
        let snapshot = snapshot_with(
            &display,
            "staged",
            Some(StageInfo {
                idx: 0,
                kind: StageKind::RenderScreensaver,
            }),
        );
        let cfg = WearConfig::default();
        let exposures = HashMap::from([(
            display.clone(),
            vec![
                ScreensaverExposureSlice {
                    span: Duration::from_secs(10),
                    luma: ScreensaverExposureLuma::Item(LumaGrid::new(vec![1.0; 9 * 16])),
                },
                ScreensaverExposureSlice {
                    span: Duration::from_secs(20),
                    luma: ScreensaverExposureLuma::Item(LumaGrid::new(vec![0.5; 9 * 16])),
                },
                ScreensaverExposureSlice {
                    span: Duration::from_secs(30),
                    luma: ScreensaverExposureLuma::Item(LumaGrid::new(vec![0.25; 9 * 16])),
                },
            ],
        )]);
        let _ = tick(
            &mut state,
            &snapshot,
            &HashMap::new(),
            &cfg,
            1_000_060,
            Duration::from_secs(60),
            None,
            None,
            &exposures,
        );
        let expected = cfg.screensaver_factor * (10.0 + 10.0 + 7.5) / 3600.0;
        assert!((state.ledgers[&display].cells[0].wear_hours - expected).abs() < 1e-12);
        assert_eq!(state.ledgers[&display].sample_count, 3);
    }

    #[test]
    fn staged_screensaver_resamples_luma_to_configured_ledger_dimensions() {
        let display = DisplayId("mon".into());
        let mut ledger = fresh_ledger(&display, 0);
        ledger.resize_grid(2, 2);
        let mut state = TrackerState::default();
        state.ledgers.insert(display.clone(), ledger);
        let snapshot = snapshot_with(
            &display,
            "staged",
            Some(StageInfo {
                idx: 0,
                kind: StageKind::RenderScreensaver,
            }),
        );
        let cfg = WearConfig {
            grid_rows: 2,
            grid_cols: 2,
            ..WearConfig::default()
        };
        let mut source = vec![0.0; 9 * 16];
        for row in 0..9 {
            for col in 0..8 {
                source[row * 16 + col] = 1.0;
            }
        }
        let luma = dormant_core::spatial_grid::LumaGrid::new(source.clone()).unwrap();
        let exposures = HashMap::from([(
            display.clone(),
            vec![ScreensaverExposureSlice {
                span: Duration::from_secs(60),
                luma: ScreensaverExposureLuma::Item(Some(luma)),
            }],
        )]);
        let _ = tick(
            &mut state,
            &snapshot,
            &HashMap::new(),
            &cfg,
            1_000_060,
            Duration::from_secs(60),
            None,
            None,
            &exposures,
        );
        let expected = dormant_core::spatial_grid::resample_area(&source, 9, 16, 2, 2).unwrap();
        for (cell, luma) in state.ledgers[&display].cells.iter().zip(expected) {
            assert!(
                (cell.wear_hours - cfg.screensaver_factor * f64::from(luma) / 60.0).abs() < 1e-12
            );
        }
    }

    #[test]
    fn screensaver_with_no_exposure_slices_reports_the_fallback() {
        let display = DisplayId("mon".into());
        let mut state = TrackerState::default();
        state
            .ledgers
            .insert(display.clone(), fresh_ledger(&display, 0));
        let snapshot = snapshot_with(
            &display,
            "staged",
            Some(StageInfo {
                idx: 0,
                kind: StageKind::RenderScreensaver,
            }),
        );
        let exposures = HashMap::from([(display.clone(), Vec::new())]);
        let logs = capture_tracing(|| {
            let _ = tick(
                &mut state,
                &snapshot,
                &HashMap::new(),
                &WearConfig::default(),
                60,
                Duration::from_secs(60),
                None,
                None,
                &exposures,
            );
        });
        assert!(
            logs.lines()
                .any(|line| line.contains("wear_screensaver_luma_fallback")
                    && line.contains("invalid_exposure_slices")),
            "an empty exposure window must log a fallback: {logs}"
        );
    }

    #[test]
    fn staged_screensaver_pending_luma_uses_uniform_factor_and_warns_once_per_episode() {
        let display = DisplayId("mon".into());
        let mut state = TrackerState::default();
        state
            .ledgers
            .insert(display.clone(), fresh_ledger(&display, 0));
        let snapshot = snapshot_with(
            &display,
            "staged",
            Some(StageInfo {
                idx: 0,
                kind: StageKind::RenderScreensaver,
            }),
        );
        let cfg = WearConfig::default();
        let exposures = HashMap::from([(
            display.clone(),
            vec![ScreensaverExposureSlice {
                span: Duration::from_secs(60),
                luma: ScreensaverExposureLuma::Item(None),
            }],
        )]);
        let log = capture_tracing(|| {
            let _ = tick(
                &mut state,
                &snapshot,
                &HashMap::new(),
                &cfg,
                1_000_060,
                Duration::from_secs(60),
                None,
                None,
                &exposures,
            );
            let _ = tick(
                &mut state,
                &snapshot,
                &HashMap::new(),
                &cfg,
                1_000_120,
                Duration::from_secs(60),
                None,
                None,
                &exposures,
            );
        });
        assert_eq!(log.matches("wear_screensaver_luma_fallback").count(), 1);
        assert!(
            state.ledgers[&display]
                .cells
                .iter()
                .all(|cell| (cell.wear_hours - 2.0 * cfg.screensaver_factor / 60.0).abs() < 1e-12)
        );
    }

    #[test]
    fn staged_screensaver_report_recovery_clears_fallback_latch() {
        let display = DisplayId("mon".into());
        let mut state = TrackerState::default();
        state
            .ledgers
            .insert(display.clone(), fresh_ledger(&display, 0));
        let snapshot = snapshot_with(
            &display,
            "staged",
            Some(StageInfo {
                idx: 0,
                kind: StageKind::RenderScreensaver,
            }),
        );
        let cfg = WearConfig::default();
        let missing = HashMap::from([(
            display.clone(),
            vec![ScreensaverExposureSlice {
                span: Duration::from_secs(60),
                luma: ScreensaverExposureLuma::Item(None),
            }],
        )]);
        let ready = HashMap::from([(
            display.clone(),
            vec![ScreensaverExposureSlice {
                span: Duration::from_secs(60),
                luma: ScreensaverExposureLuma::Item(LumaGrid::new(vec![1.0; 9 * 16])),
            }],
        )]);
        let log = capture_tracing(|| {
            let _ = tick(
                &mut state,
                &snapshot,
                &HashMap::new(),
                &cfg,
                1_000_060,
                Duration::from_secs(60),
                None,
                None,
                &missing,
            );
            let _ = tick(
                &mut state,
                &snapshot,
                &HashMap::new(),
                &cfg,
                1_000_120,
                Duration::from_secs(60),
                None,
                None,
                &ready,
            );
            let _ = tick(
                &mut state,
                &snapshot,
                &HashMap::new(),
                &cfg,
                1_000_180,
                Duration::from_secs(60),
                None,
                None,
                &missing,
            );
        });
        assert_eq!(log.matches("wear_screensaver_luma_fallback").count(), 2);
    }

    #[cfg(feature = "render")]
    #[test]
    fn screensaver_clear_reports_add_uniform_wear_without_warnings() {
        let display = DisplayId("mon".into());
        let mut state = TrackerState::default();
        state
            .ledgers
            .insert(display.clone(), fresh_ledger(&display, 0));
        let snapshot = snapshot_with(
            &display,
            "staged",
            Some(StageInfo {
                idx: 0,
                kind: StageKind::RenderScreensaver,
            }),
        );
        let cfg = WearConfig::default();
        let span = Duration::from_secs(60);
        let start = Instant::now();
        let grid = LumaGrid::new(
            (0..9 * 16)
                .map(|cell| if cell % 16 < 8 { 0.25 } else { 0.75 })
                .collect(),
        );
        let reports = [(0, None), (15, Some("image.png")), (45, None)].map(|(offset, uri)| {
            ScreensaverItemReport {
                display_id: display.clone(),
                uri: uri.map(str::to_owned),
                luma: uri.and(grid.clone()),
                observed_at: start + Duration::from_secs(offset),
            }
        });
        let journal = Arc::new(std::sync::Mutex::new(HashMap::from([(
            display.clone(),
            VecDeque::from(reports),
        )])));
        let exposures = collect_exposure_slices(&journal, &mut state, start + span, &cfg);
        let mut actions = Vec::new();
        let logs = capture_tracing(|| {
            actions = tick(
                &mut state,
                &snapshot,
                &HashMap::new(),
                &cfg,
                60,
                span,
                None,
                None,
                &exposures,
            );
        });
        assert!(
            !logs.contains("wear_screensaver_luma_fallback"),
            "clear reports must not warn about missing image luma: {logs}"
        );
        let ledger = &state.ledgers[&display];
        let uniform_hours = 30.0 / 3600.0 * cfg.screensaver_factor;
        let image_mean_hours = 30.0 / 3600.0 * cfg.screensaver_factor * 0.5;
        assert!(
            (ledger.total_on_hours - (uniform_hours + image_mean_hours)).abs() < 1e-12,
            "the ledger must count both clear spans and the image span: got {} hours",
            ledger.total_on_hours
        );
        let attributed_spans = actions
            .iter()
            .filter_map(|action| match action {
                TrackerAction::Attribute { span, .. } => Some(span.as_secs()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            attributed_spans,
            [15, 30, 15],
            "the full minute must be attributed"
        );
        for (index, cell) in ledger.cells.iter().enumerate() {
            let cols = usize::from(ledger.grid_cols);
            let image_luma = if index % cols < cols / 2 { 0.25 } else { 0.75 };
            let expected = uniform_hours + 30.0 / 3600.0 * cfg.screensaver_factor * image_luma;
            assert!(
                (cell.wear_hours - expected).abs() < 1e-12,
                "clear spans must add equal wear to every cell; only the image may vary by cell"
            );
        }
    }

    #[cfg(feature = "render")]
    #[test]
    fn staged_screensaver_uses_pre_window_item_for_leading_dwell() {
        let display = DisplayId("mon".into());
        let mut state = TrackerState::default();
        state
            .ledgers
            .insert(display.clone(), fresh_ledger(&display, 0));
        let boundary = Instant::now() + Duration::from_secs(60);
        let start = boundary.checked_sub(Duration::from_secs(60)).unwrap();
        let journal = Arc::new(std::sync::Mutex::new(HashMap::from([(
            display.clone(),
            VecDeque::from([
                ScreensaverItemReport {
                    display_id: display.clone(),
                    uri: Some("first".into()),
                    luma: dormant_core::spatial_grid::LumaGrid::new(vec![1.0; 9 * 16]),
                    observed_at: start,
                },
                ScreensaverItemReport {
                    display_id: display.clone(),
                    uri: Some("second".into()),
                    luma: dormant_core::spatial_grid::LumaGrid::new(vec![0.5; 9 * 16]),
                    observed_at: start + Duration::from_secs(30),
                },
            ]),
        )])));
        let exposures =
            collect_exposure_slices(&journal, &mut state, boundary, &WearConfig::default());
        let slices = exposures.get(&display).expect("complete journal window");
        assert_eq!(
            slices.iter().map(|slice| slice.span).collect::<Vec<_>>(),
            [Duration::from_secs(30), Duration::from_secs(30),]
        );
        assert_eq!(
            slices[0].luma,
            ScreensaverExposureLuma::Item(LumaGrid::new(vec![1.0; 9 * 16]))
        );
        assert_eq!(
            slices[1].luma,
            ScreensaverExposureLuma::Item(LumaGrid::new(vec![0.5; 9 * 16]))
        );
    }

    #[cfg(feature = "render")]
    #[test]
    fn pure_exposure_splitter_uses_entries_and_monotonic_window_only() {
        let display = DisplayId("mon".into());
        let boundary = Instant::now() + Duration::from_secs(60);
        let start = boundary.checked_sub(Duration::from_secs(60)).unwrap();
        let reports = vec![
            ScreensaverItemReport {
                display_id: display.clone(),
                uri: Some("first".into()),
                luma: dormant_core::spatial_grid::LumaGrid::new(vec![1.0; 9 * 16]),
                observed_at: start,
            },
            ScreensaverItemReport {
                display_id: display,
                uri: Some("second".into()),
                luma: dormant_core::spatial_grid::LumaGrid::new(vec![0.5; 9 * 16]),
                observed_at: start + Duration::from_secs(30),
            },
        ];
        let slices = split_exposure_slices(&reports, start, boundary).unwrap();
        assert_eq!(
            slices.iter().map(|slice| slice.span).collect::<Vec<_>>(),
            [Duration::from_secs(30), Duration::from_secs(30),]
        );
    }

    #[cfg(feature = "render")]
    #[test]
    fn exposure_at_the_tick_end_does_not_add_a_zero_duration_slice() {
        let display = DisplayId("mon".into());
        let start = Instant::now();
        let span = Duration::from_secs(5);
        let end = start + span;
        let reports = [start, end, end].map(|observed_at| ScreensaverItemReport {
            display_id: display.clone(),
            uri: None,
            luma: None,
            observed_at,
        });

        let slices = split_exposure_slices(&reports, start, end).unwrap();

        assert_eq!(
            slices.iter().map(|slice| slice.span).collect::<Vec<_>>(),
            [span],
            "reports at the tick end must not add a zero-duration exposure"
        );
    }

    #[cfg(feature = "render")]
    #[tokio::test(start_paused = true)]
    async fn first_screensaver_show_after_tracker_start_does_not_warn() {
        let display = DisplayId("mon".into());
        let mut cfg = minimal_config();
        cfg.displays.insert(
            display.0.clone(),
            display_config_with_controllers(&["command"]),
        );
        let wear_cfg = cfg.wear.clone();
        let (_config_tx, config_rx) = watch::channel(Arc::new(cfg));
        let (_executors_tx, executors_rx) = watch::channel(Arc::new(HashMap::new()));
        let (ctl_tx, _ctl_rx) = mpsc::channel(1);
        let journal = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let dir = tempfile::tempdir().unwrap();
        let tracker = spawn(WearTrackerDeps {
            config_rx,
            ctl_tx,
            executors_rx,
            handle: Arc::new(std::sync::RwLock::new(HashMap::new())),
            latest_grids: crate::active_sampler::new_latest_grids(),
            sampler_statuses: crate::active_sampler::new_sampler_statuses(),
            heat_snapshots: Arc::new(std::sync::RwLock::new(HashMap::new())),
            cancel: CancellationToken::new(),
            dir: dir.path().to_path_buf(),
            observations: ObservationHub::new(1),
            item_journal: Arc::clone(&journal),
        });
        tracker.abort();
        assert!(tracker.await.unwrap_err().is_cancelled());

        let start = Tick::now().0;
        journal
            .lock()
            .unwrap()
            .entry(display.clone())
            .or_default()
            .push_back(ScreensaverItemReport {
                display_id: display.clone(),
                uri: Some("first".into()),
                luma: dormant_core::spatial_grid::LumaGrid::new(vec![1.0; 9 * 16]),
                observed_at: start + wear_cfg.sample_interval / 2,
            });
        let mut state = TrackerState::default();
        state
            .ledgers
            .insert(display.clone(), fresh_ledger(&display, 0));
        let exposures = collect_exposure_slices(
            &journal,
            &mut state,
            start + wear_cfg.sample_interval,
            &wear_cfg,
        );
        assert_screensaver_history_outcome(&display, &mut state, &wear_cfg, &exposures, false);
    }

    #[cfg(feature = "render")]
    fn assert_screensaver_history_outcome(
        display: &DisplayId,
        state: &mut TrackerState,
        cfg: &WearConfig,
        exposures: &HashMap<DisplayId, Vec<ScreensaverExposureSlice>>,
        missing_history: bool,
    ) {
        let snapshot = snapshot_with(
            display,
            "staged",
            Some(StageInfo {
                idx: 0,
                kind: StageKind::RenderScreensaver,
            }),
        );
        let mut actions = Vec::new();
        let logs = capture_tracing(|| {
            actions = tick(
                state,
                &snapshot,
                &HashMap::new(),
                cfg,
                60,
                cfg.sample_interval,
                None,
                None,
                exposures,
            );
        });
        if missing_history {
            assert!(
                logs.lines()
                    .any(|line| line.contains("wear_screensaver_luma_fallback")
                        && line.contains("item_journal_incomplete")),
                "missing history must still warn: {logs}"
            );
        } else {
            assert!(
                !logs.contains("wear_screensaver_luma_fallback"),
                "first show must not warn about incomplete history: {logs}"
            );
        }
        let attributed_span = actions
            .iter()
            .filter_map(|action| match action {
                TrackerAction::Attribute {
                    display: id, span, ..
                } if id == display => Some(*span),
                _ => None,
            })
            .sum::<Duration>();
        assert_eq!(attributed_span, cfg.sample_interval);
        let expected_wear = cfg.screensaver_factor * attributed_span.as_secs_f64() / 3600.0;
        assert!(
            state.ledgers[display]
                .cells
                .iter()
                .all(|cell| (cell.wear_hours - expected_wear).abs() < 1e-12)
        );
    }

    #[cfg(feature = "render")]
    #[test]
    fn staged_screensaver_dropped_history_warns_and_degrades_to_uniform_factor() {
        let display = DisplayId("mon".into());
        let mut state = TrackerState::default();
        state
            .ledgers
            .insert(display.clone(), fresh_ledger(&display, 0));
        let boundary = Instant::now() + Duration::from_secs(60);
        let start = boundary.checked_sub(Duration::from_secs(60)).unwrap();
        let journal = Arc::new(std::sync::Mutex::new(HashMap::from([(
            display.clone(),
            VecDeque::from([ScreensaverItemReport {
                display_id: display.clone(),
                uri: None,
                luma: None,
                observed_at: start.checked_sub(Duration::from_secs(60)).unwrap(),
            }]),
        )])));
        let cfg = WearConfig::default();
        let _ = collect_exposure_slices(&journal, &mut state, start, &cfg);
        journal.lock().unwrap().insert(
            display.clone(),
            VecDeque::from([ScreensaverItemReport {
                display_id: display.clone(),
                uri: Some("late".into()),
                luma: dormant_core::spatial_grid::LumaGrid::new(vec![1.0; 9 * 16]),
                observed_at: start + Duration::from_secs(30),
            }]),
        );
        let exposures = collect_exposure_slices(&journal, &mut state, boundary, &cfg);
        assert_screensaver_history_outcome(&display, &mut state, &cfg, &exposures, true);
        let fallback = exposures.get(&display).expect("incomplete window marker");
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0].span, Duration::from_secs(60));
        assert_eq!(fallback[0].luma, ScreensaverExposureLuma::MissingHistory);
    }

    #[cfg(feature = "render")]
    #[test]
    fn screensaver_journal_lock_failure_warns_and_preserves_wear() {
        let display = DisplayId("mon".into());
        let mut state = TrackerState::default();
        state
            .ledgers
            .insert(display.clone(), fresh_ledger(&display, 0));
        let journal = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let locked_journal = Arc::clone(&journal);
        assert!(
            std::thread::spawn(move || {
                let _guard = locked_journal.lock().unwrap();
                panic!("poison item journal");
            })
            .join()
            .is_err()
        );

        let cfg = WearConfig::default();
        let exposures = collect_exposure_slices(&journal, &mut state, Instant::now(), &cfg);
        assert_screensaver_history_outcome(&display, &mut state, &cfg, &exposures, true);
    }

    #[test]
    fn staged_black_attributes_exactly_zero_even_with_stale_item_report() {
        let cfg = WearConfig::default();

        let display = DisplayId("black".into());
        let mut state = TrackerState::default();
        state
            .ledgers
            .insert(display.clone(), fresh_ledger(&display, 0));
        let snapshot = snapshot_with(
            &display,
            "staged",
            Some(StageInfo {
                idx: 0,
                kind: StageKind::RenderBlack,
            }),
        );
        let luma = dormant_core::spatial_grid::LumaGrid::new(vec![1.0; 9 * 16]).unwrap();
        let exposures = HashMap::from([(
            display.clone(),
            vec![ScreensaverExposureSlice {
                span: Duration::from_secs(60),
                luma: ScreensaverExposureLuma::Item(Some(luma)),
            }],
        )]);
        let actions = tick(
            &mut state,
            &snapshot,
            &HashMap::new(),
            &cfg,
            1_000_060,
            Duration::from_secs(60),
            None,
            None,
            &exposures,
        );
        let (_, norm) = find_attribute(&actions, &display).expect("Attribute action");
        assert_eq!(norm, 0.0);

        let display2 = DisplayId("blanked".into());
        let mut state2 = TrackerState::default();
        state2
            .ledgers
            .insert(display2.clone(), fresh_ledger(&display2, 0));
        let snapshot2 = snapshot_with(&display2, "blanked", None);
        let actions2 = tick(
            &mut state2,
            &snapshot2,
            &HashMap::new(),
            &cfg,
            1_000_060,
            Duration::from_secs(60),
            None,
            None,
            &HashMap::new(),
        );
        let (_, norm2) = find_attribute(&actions2, &display2).expect("Attribute action");
        assert_eq!(norm2, 0.0);
    }

    #[test]
    fn wear_schema_version_remains_one_after_spatial_attribution() {
        let display = DisplayId("mon".into());
        let mut state = TrackerState::default();
        state
            .ledgers
            .insert(display.clone(), fresh_ledger(&display, 0));
        let snapshot = snapshot_with(
            &display,
            "staged",
            Some(StageInfo {
                idx: 0,
                kind: StageKind::RenderScreensaver,
            }),
        );
        let exposures = HashMap::from([(
            display.clone(),
            vec![ScreensaverExposureSlice {
                span: Duration::from_secs(60),
                luma: ScreensaverExposureLuma::Item(LumaGrid::new(vec![0.5; 9 * 16])),
            }],
        )]);
        let _ = tick(
            &mut state,
            &snapshot,
            &HashMap::new(),
            &WearConfig::default(),
            1_000_060,
            Duration::from_secs(60),
            None,
            None,
            &exposures,
        );
        assert_eq!(state.ledgers[&display].schema_version, WEAR_SCHEMA_VERSION);
        assert_eq!(WEAR_SCHEMA_VERSION, 1);
    }

    /// T7 review S2 (RED-first without the fix): spec §4.3.3's rate-limit
    /// note ("rate-limited to once per display per hour") — the minimal
    /// spec-conformant reading implemented here is "once per fallback
    /// EPISODE, reset on the next successful sample" (cheaper and at least
    /// as conservative as a fixed hourly window, and testable without a
    /// fake clock). Two consecutive no-sample ticks must log
    /// `wear_sample_fallback` only ONCE; a successful sample in between
    /// resets the latch so a LATER fallback episode logs again.
    #[test]
    fn sample_fallback_logs_once_per_episode_and_resets_on_success() {
        let display = DisplayId("mon".into());
        let mut state = TrackerState::default();
        state
            .ledgers
            .insert(display.clone(), fresh_ledger(&display, 0));
        let snapshot = snapshot_with(&display, "active", None);
        let cfg = WearConfig::default();

        let log = capture_tracing(|| {
            // Episode 1: two consecutive no-sample ticks.
            let _ = tick(
                &mut state,
                &snapshot,
                &HashMap::new(),
                &cfg,
                1_000_060,
                Duration::from_secs(60),
                None,
                None,
                &HashMap::new(),
            );
            let _ = tick(
                &mut state,
                &snapshot,
                &HashMap::new(),
                &cfg,
                1_000_120,
                Duration::from_secs(60),
                None,
                None,
                &HashMap::new(),
            );
        });
        assert_eq!(
            log.matches("wear_sample_fallback").count(),
            1,
            "two consecutive fallback ticks must log only once: {log}"
        );

        // A successful sample resets the latch...
        let mut samples = HashMap::new();
        samples.insert(
            display.clone(),
            Some(PanelState {
                power: None,
                brightness: Some(50),
            }),
        );
        let log2 = capture_tracing(|| {
            let _ = tick(
                &mut state,
                &snapshot,
                &samples,
                &cfg,
                1_000_180,
                Duration::from_secs(60),
                None,
                None,
                &HashMap::new(),
            );
            // ...so a LATER fallback episode logs again.
            let _ = tick(
                &mut state,
                &snapshot,
                &HashMap::new(),
                &cfg,
                1_000_240,
                Duration::from_secs(60),
                None,
                None,
                &HashMap::new(),
            );
        });
        assert_eq!(
            log2.matches("wear_sample_fallback").count(),
            1,
            "a fallback episode after a successful sample must log again: {log2}"
        );
    }

    #[test]
    fn unknown_phase_falls_back() {
        let display = DisplayId("mon".into());
        let mut state = TrackerState::default();
        state
            .ledgers
            .insert(display.clone(), fresh_ledger(&display, 0));
        // A genuinely unenumerated phase (spec §4.2's table names `active`,
        // `grace`, `staged`, `blanking`/`blanked`/`waking` explicitly —
        // `waking` IS one of those named phases but has no dedicated
        // attribution row, so it (like any truly novel phase literal)
        // falls to the fail-toward-overcounting fallback arm). This must
        // NOT be `"grace"` — see `grace_phase_attributes_with_read_brightness`
        // below (T7 review M4): `grace` has its own attribution row.
        let snapshot = snapshot_with(&display, "waking", None);
        let cfg = WearConfig::default();
        let actions = tick(
            &mut state,
            &snapshot,
            &HashMap::new(),
            &cfg,
            1_000_060,
            Duration::from_secs(60),
            None,
            None,
            &HashMap::new(),
        );
        let (_, norm) = find_attribute(&actions, &display).expect("Attribute action");
        assert!((norm - cfg.fallback_brightness).abs() < 1e-9);
    }

    /// T7 review M4 (RED-first): spec §4.2's attribution table pins
    /// `phase active OR grace` to the SAME row — `span × brightness_norm`
    /// via a real `read_state()` sample, not the unknown-phase fallback.
    /// `"grace"` is the display-still-fully-on countdown window before a
    /// blank; treating it as `unknown` (the pre-fix behavior) silently
    /// under/over-attributes wear on every single blank cycle. Mirrors
    /// `active_phase_attributes_with_read_brightness` exactly except for
    /// the phase literal.
    #[test]
    fn grace_phase_attributes_with_read_brightness() {
        let display = DisplayId("mon".into());
        let mut state = TrackerState::default();
        state
            .ledgers
            .insert(display.clone(), fresh_ledger(&display, 0));
        let snapshot = snapshot_with(&display, "grace", None);
        let mut samples = HashMap::new();
        samples.insert(
            display.clone(),
            Some(PanelState {
                power: None,
                brightness: Some(80),
            }),
        );
        let cfg = WearConfig::default();
        let actions = tick(
            &mut state,
            &snapshot,
            &samples,
            &cfg,
            1_000_060,
            Duration::from_secs(60),
            None,
            None,
            &HashMap::new(),
        );
        let (_, norm) = find_attribute(&actions, &display).expect("Attribute action");
        assert!(
            (norm - 0.8).abs() < 1e-9,
            "grace must attribute via the real brightness sample, like active, not fallback: {norm}"
        );
    }

    #[test]
    fn span_clamped_after_gap() {
        let display = DisplayId("mon".into());
        let cfg = WearConfig::default();
        let mut ledger = fresh_ledger(&display, 0);
        ledger.last_sample_at_epoch_s = Some(0);
        let mut state = TrackerState::default();
        state.ledgers.insert(display.clone(), ledger);
        let now = cfg.sample_interval.as_secs() * 10;
        let snapshot = snapshot_with(&display, "active", None);
        let mut samples = HashMap::new();
        samples.insert(
            display.clone(),
            Some(PanelState {
                power: None,
                brightness: Some(100),
            }),
        );
        let actions = tick(
            &mut state,
            &snapshot,
            &samples,
            &cfg,
            now,
            cfg.sample_interval.saturating_mul(10),
            None,
            None,
            &HashMap::new(),
        );
        let (span, _) = find_attribute(&actions, &display).expect("Attribute action");
        assert_eq!(span, Duration::from_secs(cfg.sample_interval.as_secs() * 2));
    }

    #[test]
    fn dwell_edge_records_observed_and_clears_advisory() {
        let display = DisplayId("mon".into());
        let cfg = WearConfig::default();
        let mut state = TrackerState::default();
        state
            .ledgers
            .insert(display.clone(), fresh_ledger(&display, 0));
        state.dwell_start.insert(display.clone(), Some(0));
        state.advisory_active.insert(display.clone(), true);
        let now = 11 * 60; // 11 minutes dark — over the 10m short_cycle_dwell default
        let snapshot = snapshot_with(&display, "active", None);
        let mut samples = HashMap::new();
        samples.insert(
            display.clone(),
            Some(PanelState {
                power: None,
                brightness: Some(100),
            }),
        );
        let _ = tick(
            &mut state,
            &snapshot,
            &samples,
            &cfg,
            now,
            Duration::from_secs(60),
            None,
            None,
            &HashMap::new(),
        );
        let ledger = state.ledgers.get(&display).unwrap();
        assert_eq!(ledger.last_long_dwell_epoch_s, Some(now));
        assert_eq!(state.advisory_active.get(&display).copied(), Some(false));
    }

    #[test]
    fn short_dwell_not_recorded() {
        let display = DisplayId("mon".into());
        let cfg = WearConfig::default();
        let mut state = TrackerState::default();
        state
            .ledgers
            .insert(display.clone(), fresh_ledger(&display, 0));
        state.dwell_start.insert(display.clone(), Some(0));
        let now = 3 * 60; // 3 minutes — under the 10m default
        let snapshot = snapshot_with(&display, "active", None);
        let mut samples = HashMap::new();
        samples.insert(
            display.clone(),
            Some(PanelState {
                power: None,
                brightness: Some(100),
            }),
        );
        let _ = tick(
            &mut state,
            &snapshot,
            &samples,
            &cfg,
            now,
            Duration::from_secs(60),
            None,
            None,
            &HashMap::new(),
        );
        let ledger = state.ledgers.get(&display).unwrap();
        assert_eq!(ledger.last_long_dwell_epoch_s, None);
    }

    #[test]
    fn advisory_emitted_once_from_baseline() {
        let display = DisplayId("mon".into());
        let cfg = WearConfig::default();
        let mut state = TrackerState::default();
        state
            .ledgers
            .insert(display.clone(), fresh_ledger(&display, 0));
        let now = cfg.advisory_after.as_secs() + 1;
        let snapshot = snapshot_with(&display, "active", None);
        let mut samples = HashMap::new();
        samples.insert(
            display.clone(),
            Some(PanelState {
                power: None,
                brightness: Some(100),
            }),
        );

        let actions1 = tick(
            &mut state,
            &snapshot,
            &samples,
            &cfg,
            now,
            Duration::from_secs(60),
            None,
            None,
            &HashMap::new(),
        );
        let count1 = actions1
            .iter()
            .filter(|a| matches!(a, TrackerAction::EmitAdvisory { .. }))
            .count();
        assert_eq!(count1, 1);

        let actions2 = tick(
            &mut state,
            &snapshot,
            &samples,
            &cfg,
            now + 1,
            Duration::from_secs(60),
            None,
            None,
            &HashMap::new(),
        );
        let count2 = actions2
            .iter()
            .filter(|a| matches!(a, TrackerAction::EmitAdvisory { .. }))
            .count();
        assert_eq!(count2, 0);
    }

    #[test]
    fn persist_and_snapshot_fire_at_the_interval_boundary() {
        let display = DisplayId("mon".into());
        let cfg = WearConfig {
            persist_interval: Duration::from_secs(120),
            ..WearConfig::default()
        };
        let mut state = TrackerState::default();
        state
            .ledgers
            .insert(display.clone(), fresh_ledger(&display, 1000));
        state.last_persist_epoch_s.insert(display.clone(), 1000);
        let snapshot = snapshot_with(&display, "active", None);

        for (now, due) in [(1119, false), (1120, true), (1121, false), (1241, true)] {
            let actions = tick(
                &mut state,
                &snapshot,
                &HashMap::new(),
                &cfg,
                now,
                Duration::from_secs(60),
                None,
                None,
                &HashMap::new(),
            );
            assert_eq!(
                actions.iter().any(|action| matches!(
                    action,
                    TrackerAction::Persist { display: target } if target == &display
                )),
                due,
                "persist only when the full interval has elapsed (epoch {now})"
            );
            assert_eq!(
                actions.iter().any(|action| matches!(
                    action,
                    TrackerAction::EmitSnapshot { display: target, .. } if target == &display
                )),
                due,
                "publish the snapshot on the same tick as the persist (epoch {now})"
            );
        }
    }

    #[test]
    fn disabled_produces_no_actions() {
        let display = DisplayId("mon".into());
        let mut state = TrackerState::default();
        state
            .ledgers
            .insert(display.clone(), fresh_ledger(&display, 0));
        let snapshot = snapshot_with(&display, "active", None);
        let cfg = WearConfig {
            enabled: false,
            ..WearConfig::default()
        };
        let actions = tick(
            &mut state,
            &snapshot,
            &HashMap::new(),
            &cfg,
            1000,
            Duration::from_secs(60),
            None,
            None,
            &HashMap::new(),
        );
        assert_eq!(actions, Vec::<TrackerAction>::new());
    }

    #[test]
    fn grid_resize_applies_when_config_dims_differ() {
        let display = DisplayId("mon".into());
        let mut state = TrackerState::default();
        state
            .ledgers
            .insert(display.clone(), fresh_ledger(&display, 0)); // 9x16
        let snapshot = snapshot_with(&display, "active", None);
        let mut samples = HashMap::new();
        samples.insert(
            display.clone(),
            Some(PanelState {
                power: None,
                brightness: Some(100),
            }),
        );
        let cfg = WearConfig {
            grid_rows: 4,
            grid_cols: 4,
            ..WearConfig::default()
        };
        let _ = tick(
            &mut state,
            &snapshot,
            &samples,
            &cfg,
            1_000_060,
            Duration::from_secs(60),
            None,
            None,
            &HashMap::new(),
        );
        let ledger = state.ledgers.get(&display).unwrap();
        assert_eq!((ledger.grid_rows, ledger.grid_cols), (4, 4));
    }

    // ── Step 5: persistence (tempdir) ────────────────────────────────────────

    #[test]
    fn tick_resizes_when_either_grid_dimension_changes_alone() {
        let display = DisplayId("mon".into());
        let snapshot = snapshot_with(&display, "active", None);
        for (rows, cols) in [(5, 16), (9, 8)] {
            let mut state = TrackerState::default();
            state
                .ledgers
                .insert(display.clone(), fresh_ledger(&display, 0));
            let cfg = WearConfig {
                grid_rows: rows,
                grid_cols: cols,
                ..WearConfig::default()
            };
            let _ = tick(
                &mut state,
                &snapshot,
                &HashMap::new(),
                &cfg,
                60,
                Duration::from_secs(60),
                None,
                None,
                &HashMap::new(),
            );
            let ledger = &state.ledgers[&display];
            assert_eq!(
                (ledger.grid_rows, ledger.grid_cols),
                (rows, cols),
                "wear must use the configured grid even if only one dimension changed"
            );
        }
    }

    #[test]
    fn persist_then_load_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let identity = WearIdentity {
            key: "mon".into(),
            display_name: "mon".into(),
            config_display_id: None,
        };
        let mut ledger = WearLedger::new(identity.clone(), PanelType::QdOled, 9, 16, 0);
        ledger.attribute_uniform(Duration::from_secs(3600), 0.5);
        persist_ledger(dir.path(), "mon", &ledger).unwrap();

        let result = load_or_create_ledger(
            dir.path(),
            "mon",
            "mon",
            identity,
            PanelType::QdOled,
            9,
            16,
            100,
            &ObservationHub::new(1),
        );
        assert!(
            !result.needs_seed,
            "loaded from an existing file — must not re-seed"
        );
        assert!(!result.persist_readonly);
        assert_eq!(result.ledger.total_on_hours, ledger.total_on_hours);
        assert_eq!(result.ledger.schema_version, WEAR_SCHEMA_VERSION);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join("wear-mon.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o644);
        }
    }

    #[test]
    fn canonical_ledger_warns_only_if_a_distinct_legacy_file_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let key = ledger_identity_key("mon");
        let canonical = dir.path().join(format!("wear-{key}.json"));
        let legacy = dir.path().join("wear-mon.json");
        std::fs::write(canonical, "canonical").unwrap();

        for (legacy_key, warns) in [("mon", false), ("mon", true), (key.as_str(), false)] {
            let log = capture_tracing(|| {
                let result = read_ledger_contents(dir.path(), &key, legacy_key, "mon");
                assert!(matches!(result, Ok(ledger) if ledger.contents == "canonical"));
            });
            assert_eq!(
                log.contains("wear_ledger_legacy_ignored"),
                warns,
                "warn only when a distinct legacy file is ignored"
            );
            std::fs::write(&legacy, "legacy").unwrap();
        }
    }

    #[test]
    fn loading_a_ledger_reports_when_its_runtime_identity_changes() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = adoption_fixture("panel", 4.0, 1);
        let key = ledger_identity_key("panel");
        persist_ledger(dir.path(), &key, &ledger).unwrap();
        let mut identity = ledger.identity;
        identity.config_display_id = Some("renamed-display".into());

        let log = capture_tracing(|| {
            let result = load_or_create_ledger(
                dir.path(),
                &key,
                "panel",
                identity.clone(),
                ledger.panel_type,
                ledger.grid_rows,
                ledger.grid_cols,
                100,
                &ObservationHub::new(1),
            );
            assert_eq!(result.ledger.identity, identity);
        });
        assert!(
            log.contains("wear_identity_refreshed"),
            "report a runtime identity change without losing its ledger"
        );
    }

    /// Issue #94: two `persist_ledger` calls for the SAME key must never
    /// derive the same tmp filename — the old fixed `wear-<key>.json.tmp`
    /// let a shutdown persist race a periodic Persist for the same display
    /// and interleave their write/rename, corrupting the final file (CI:
    /// `wear_shutdown_persists_final_ledger` saw a JSON blend). RED against
    /// the pre-fix derivation: a fixed-name `tmp_filename` would return the
    /// same string both calls and this assertion would fail.
    #[test]
    fn tmp_filename_is_unique_per_call_for_the_same_key() {
        let a = tmp_filename("mon");
        let b = tmp_filename("mon");
        assert_ne!(
            a, b,
            "two persists for the same key must use distinct tmp paths"
        );
    }

    /// Issue #94 follow-up: `is_wear_persist_tmp` must recognize a real
    /// `tmp_filename` output, and must NOT match a final ledger or any
    /// unrelated file — a false positive here would delete a live ledger.
    #[test]
    fn tmp_sweep_keeps_a_file_at_the_exact_cutoff() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("wear-boundary.json.tmp.1.1");
        std::fs::write(&file, "ledger bytes").unwrap();
        let cutoff = file.metadata().unwrap().modified().unwrap();

        prune_wear_temps_before(dir.path(), cutoff);

        assert!(
            file.exists(),
            "a file at the cutoff is not older than the cutoff"
        );
    }

    #[test]
    fn is_wear_persist_tmp_matches_only_persist_tmp_files() {
        assert!(is_wear_persist_tmp("wear-x.json.tmp.123.0"));
        assert!(is_wear_persist_tmp(&tmp_filename("mon")));
        assert!(!is_wear_persist_tmp("wear-x.json"));
        assert!(!is_wear_persist_tmp("wear-x.json.corrupt.100"));
        assert!(!is_wear_persist_tmp("config.toml.tmp.fresh"));
        assert!(!is_wear_persist_tmp("unrelated.txt"));
    }

    #[test]
    fn tmp_sweep_removes_only_old_persistence_files() {
        let dir = tempfile::tempdir().unwrap();
        let stale = dir.path().join("wear-old.json.tmp.1.1");
        let recent = dir.path().join("wear-recent.json.tmp.1.2");
        let unrelated = dir.path().join("backup.json.tmp.1.3");
        let final_ledger = dir.path().join("wear-old.json");
        for path in [&stale, &recent, &unrelated, &final_ledger] {
            std::fs::write(path, "ledger bytes").unwrap();
        }
        let old_time = std::time::SystemTime::now() - Duration::from_secs(7200);
        for path in [&stale, &unrelated, &final_ledger] {
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(old_time)
                .unwrap();
        }

        let log = capture_tracing(|| {
            let sweep = std::panic::catch_unwind(|| prune_stale_wear_temps(dir.path()));
            assert!(
                sweep.is_ok(),
                "the sweep must count one removal without overflow"
            );
        });

        assert!(!stale.exists(), "the old persistence file must be removed");
        for path in [&recent, &unrelated, &final_ledger] {
            assert!(path.exists(), "the sweep must leave {}", path.display());
        }
        assert!(
            log.lines()
                .any(|line| line.contains("wear_tmp_pruned") && line.contains("count=1")),
            "the sweep must report that it removed one file: {log}"
        );
        let log = capture_tracing(|| prune_stale_wear_temps(dir.path()));
        assert!(
            !log.contains("wear_tmp_pruned"),
            "a sweep without removals must not report a removal: {log}"
        );
    }

    #[test]
    fn corrupt_file_renamed_aside_and_fresh_started() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wear-mon.json");
        std::fs::write(&path, "{ not json").unwrap();
        let identity = WearIdentity {
            key: "mon".into(),
            display_name: "mon".into(),
            config_display_id: None,
        };
        let now = 12_345;
        let result = load_or_create_ledger(
            dir.path(),
            "mon",
            "mon",
            identity,
            PanelType::Unknown,
            9,
            16,
            now,
            &ObservationHub::new(1),
        );
        assert_eq!(result.ledger.total_on_hours, 0.0);
        assert!(!result.needs_seed, "corrupt-recovery must not re-seed");
        assert!(!result.persist_readonly);
        let corrupt_path = dir.path().join(format!("wear-mon.json.corrupt.{now}"));
        assert!(corrupt_path.exists(), "corrupt file must be renamed aside");
        assert!(!path.exists(), "original corrupt path must be gone");
    }

    #[test]
    fn corrupt_rename_failure_marks_persist_readonly_and_skips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wear-mon.json");
        std::fs::write(&path, "{ not json").unwrap();
        let now = 999;
        // Pre-create the corrupt-target path as a DIRECTORY so the rename
        // deterministically fails (EISDIR), regardless of process uid.
        std::fs::create_dir(dir.path().join(format!("wear-mon.json.corrupt.{now}"))).unwrap();
        let identity = WearIdentity {
            key: "mon".into(),
            display_name: "mon".into(),
            config_display_id: None,
        };
        let result = load_or_create_ledger(
            dir.path(),
            "mon",
            "mon",
            identity,
            PanelType::Unknown,
            9,
            16,
            now,
            &ObservationHub::new(1),
        );
        assert!(
            result.persist_readonly,
            "rename failure must mark persist-readonly (skip persist for this display)"
        );
        assert!(!result.needs_seed);
    }

    #[tokio::test]
    async fn corrupt_rename_failure_logs_wear_ledger_corrupt_not_persist_failed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wear-mon.json");
        std::fs::write(&path, "{ not json").unwrap();
        let now = 999;
        std::fs::create_dir(dir.path().join(format!("wear-mon.json.corrupt.{now}"))).unwrap();
        let identity = WearIdentity {
            key: "mon".into(),
            display_name: "mon".into(),
            config_display_id: None,
        };

        let observations = ObservationHub::new(1);
        let mut observation_rx = observations.subscribe();
        let result = load_or_create_ledger(
            dir.path(),
            "mon",
            "mon",
            identity,
            PanelType::Unknown,
            9,
            16,
            now,
            &observations,
        );

        assert!(result.persist_readonly);
        assert!(matches!(
            observation_rx.recv().await,
            Ok(DaemonObservation::WearLedgerCorrupt {
                path: observed_path,
                rename_error,
            }) if observed_path == path && !rename_error.is_empty()
        ));
    }

    #[test]
    fn future_schema_version_loads_read_only_and_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let identity = WearIdentity {
            key: "mon".into(),
            display_name: "mon".into(),
            config_display_id: None,
        };
        let mut future = WearLedger::new(identity.clone(), PanelType::Unknown, 9, 16, 0);
        future.schema_version = 99;
        let path = dir.path().join("wear-mon.json");
        let original = serde_json::to_string(&future).unwrap();
        std::fs::write(&path, &original).unwrap();

        let result = load_or_create_ledger(
            dir.path(),
            "mon",
            "mon",
            identity,
            PanelType::Unknown,
            9,
            16,
            500,
            &ObservationHub::new(1),
        );
        assert!(result.persist_readonly);
        assert!(
            !result.needs_seed,
            "an existing (if future) file must not seed"
        );
        assert_eq!(result.ledger.schema_version, WEAR_SCHEMA_VERSION);

        let mut ledger = result.ledger;
        ledger.attribute_uniform(Duration::from_secs(3600), 1.0);
        if !result.persist_readonly {
            persist_ledger(dir.path(), "mon", &ledger).unwrap();
        }
        let after = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            after, original,
            "future-version file must never be overwritten"
        );
    }

    /// T7 review S3: the test above (`future_schema_version_loads_read_only_
    /// and_never_overwrites`) never calls `apply_actions` — it re-implements
    /// the `if !result.persist_readonly { persist_ledger(...) }` gate
    /// itself, so it does not exercise the REAL shell-level enforcement
    /// (the `state.persist_readonly.contains(&display_id) { continue; }`
    /// guard inside `apply_actions`'s `Persist` handler). This test drives
    /// `apply_actions` directly with a future-version ledger present and
    /// asserts the file bytes are byte-identical afterward — closing the
    /// gap the review proved was invisible to the suite (removing the
    /// `apply_actions` guard left every existing test green).
    #[tokio::test]
    async fn apply_actions_never_persists_a_future_version_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let display = DisplayId("mon".into());
        let identity = WearIdentity {
            key: "mon".into(),
            display_name: "mon".into(),
            config_display_id: None,
        };
        let mut future = WearLedger::new(identity.clone(), PanelType::Unknown, 9, 16, 0);
        future.schema_version = 99;
        let path = dir.path().join("wear-mon.json");
        let original = serde_json::to_string(&future).unwrap();
        std::fs::write(&path, &original).unwrap();

        // Load through the real path — this is what actually populates
        // `persist_readonly` in production.
        let result = load_or_create_ledger(
            dir.path(),
            "mon",
            "mon",
            identity,
            PanelType::Unknown,
            9,
            16,
            500,
            &ObservationHub::new(1),
        );
        assert!(
            result.persist_readonly,
            "sanity: must have loaded read-only"
        );

        let mut state = TrackerState::default();
        state.storage_key.insert(display.clone(), "mon".to_string());
        state.persist_readonly.insert(display.clone());
        // Mutate the in-memory ledger so a persist WOULD be observable on
        // disk if the guard failed to stop it.
        let mut ledger = result.ledger;
        ledger.attribute_uniform(Duration::from_secs(3600), 1.0);
        state.ledgers.insert(display.clone(), ledger);

        let executors: HashMap<DisplayId, Arc<dyn CommandSink>> = HashMap::new();
        let (ctl_tx, mut ctl_rx) = mpsc::channel(8);
        tokio::spawn(async move { while ctl_rx.recv().await.is_some() {} });

        let actions = vec![TrackerAction::Persist {
            display: display.clone(),
        }];
        // THE REAL PRODUCTION PATH — not a re-implementation of the guard.
        apply_actions(&mut state, actions, &executors, &ctl_tx, dir.path()).await;

        let after = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            after, original,
            "apply_actions must never overwrite a future-version (persist_readonly) ledger"
        );
    }

    // ── panel_type sync: config-declared, never auto-detected ───────────

    /// Load path: a ledger persisted with `panel_type = Unknown` must adopt
    /// the config's current `panel_type` on load — config is the declared
    /// source of truth, spec: config-declared, never auto-detected.
    #[test]
    fn load_or_create_ledger_adopts_config_panel_type_over_disk() {
        let dir = tempfile::tempdir().unwrap();
        let identity = WearIdentity {
            key: "mon".into(),
            display_name: "mon".into(),
            config_display_id: None,
        };
        // Persist a ledger with Unknown — simulating a pre-config-declaration
        // ledger created before the operator set panel_type.
        let mut disk_ledger = WearLedger::new(identity.clone(), PanelType::Unknown, 9, 16, 0);
        disk_ledger.attribute_uniform(Duration::from_secs(3600), 1.0);
        persist_ledger(dir.path(), "mon", &disk_ledger).unwrap();

        // Config now declares QdOled — load must adopt it.
        let result = load_or_create_ledger(
            dir.path(),
            "mon",
            "mon",
            identity,
            PanelType::QdOled,
            9,
            16,
            500,
            &ObservationHub::new(1),
        );
        assert!(!result.needs_seed, "existing ledger must not re-seed");
        assert!(!result.persist_readonly);
        assert_eq!(
            result.ledger.panel_type,
            PanelType::QdOled,
            "config panel_type must win over the on-disk value"
        );
        // Wear data is preserved: only panel_type should change.
        assert!(
            (result.ledger.total_on_hours - disk_ledger.total_on_hours).abs() < 1e-9,
            "wear data must be preserved when only panel_type changes"
        );
    }

    /// Reload path: a display already in `state.resolved` must pick up a
    /// mid-run config change to `panel_type` and mark itself dirty so the
    /// new value survives a daemon restart.
    #[test]
    fn ensure_ledgers_loaded_refreshes_panel_type_for_resolved_display() {
        let dir = tempfile::tempdir().unwrap();
        let display = DisplayId("mon".into());

        // First load: panel_type = Unknown (the default).
        let mut cfg = minimal_config();
        cfg.displays.insert(
            "mon".to_string(),
            display_config_with_controllers(&["command"]),
        );

        let mut state = TrackerState::default();
        let executors = fake_executors(&[(&display, None)]);
        ensure_ledgers_loaded(
            &mut state,
            &cfg,
            &executors,
            dir.path(),
            0,
            &ObservationHub::new(1),
        );

        assert_eq!(
            state.ledgers.get(&display).unwrap().panel_type,
            PanelType::Unknown
        );
        assert!(state.resolved.contains(&display));

        // Operator edits config: panel_type changes to QdOled.
        cfg.displays.get_mut("mon").unwrap().panel_type = PanelType::QdOled;

        // A subsequent tick (or reload) calls ensure_ledgers_loaded again —
        // the resolved display must pick up the new panel_type.
        ensure_ledgers_loaded(
            &mut state,
            &cfg,
            &executors,
            dir.path(),
            0,
            &ObservationHub::new(1),
        );

        assert_eq!(
            state.ledgers.get(&display).unwrap().panel_type,
            PanelType::QdOled,
            "panel_type must adopt config's current value for already-resolved displays"
        );
        // Dirty marker: last_persist_epoch_s reset to 0 so the next tick's
        // persist-interval check emits a Persist action.
        assert_eq!(
            state.last_persist_epoch_s.get(&display).copied(),
            Some(0),
            "dirty marker must force a persist so the change survives restart"
        );
    }

    #[test]
    fn seed_action_only_when_ledger_absent() {
        let dir = tempfile::tempdir().unwrap();
        let identity = WearIdentity {
            key: "mon".into(),
            display_name: "mon".into(),
            config_display_id: None,
        };
        // Brand new — no file — needs_seed true.
        let fresh = load_or_create_ledger(
            dir.path(),
            "mon",
            "mon",
            identity.clone(),
            PanelType::Unknown,
            9,
            16,
            0,
            &ObservationHub::new(1),
        );
        assert!(fresh.needs_seed);
        persist_ledger(dir.path(), "mon", &fresh.ledger).unwrap();

        // Second load, file now exists — needs_seed false.
        let again = load_or_create_ledger(
            dir.path(),
            "mon",
            "mon",
            identity,
            PanelType::Unknown,
            9,
            16,
            100,
            &ObservationHub::new(1),
        );
        assert!(!again.needs_seed);
    }

    #[test]
    fn legacy_ledger_read_distinguishes_missing_from_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let key = ledger_identity_key("mon");
        assert!(
            matches!(
                read_ledger_contents(dir.path(), &key, "mon", "mon"),
                Err(LedgerReadError::Absent)
            ),
            "an absent legacy ledger must allow seeding"
        );

        let legacy = dir.path().join("wear-mon.json");
        std::fs::write(&legacy, [0xff]).unwrap();
        assert!(
            matches!(
                read_ledger_contents(dir.path(), &key, "mon", "mon"),
                Err(LedgerReadError::Unreadable { path, .. }) if path == legacy
            ),
            "an unreadable legacy ledger must not be treated as absent"
        );
    }

    #[tokio::test]
    async fn unreadable_ledger_is_never_overwritten_by_persist() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wear-mon.json");
        let original = vec![0xff, 0xfe, 0xfd];
        std::fs::write(&path, &original).unwrap();
        let identity = WearIdentity {
            key: "mon".into(),
            display_name: "mon".into(),
            config_display_id: None,
        };

        let observations = ObservationHub::new(1);
        let mut observation_rx = observations.subscribe();
        let result = load_or_create_ledger(
            dir.path(),
            "mon",
            "mon",
            identity.clone(),
            PanelType::Unknown,
            9,
            16,
            500,
            &observations,
        );
        let persist_readonly = result.persist_readonly;
        let needs_seed = result.needs_seed;
        let display = DisplayId("mon".into());
        let mut state = TrackerState::default();
        state.storage_key.insert(display.clone(), "mon".into());
        if persist_readonly {
            state.persist_readonly.insert(display.clone());
        }
        state.ledgers.insert(display.clone(), result.ledger);
        let (ctl_tx, mut ctl_rx) = mpsc::channel(1);
        tokio::spawn(async move { while ctl_rx.recv().await.is_some() {} });

        apply_actions(
            &mut state,
            vec![TrackerAction::Persist { display }],
            &HashMap::new(),
            &ctl_tx,
            dir.path(),
        )
        .await;

        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert!(persist_readonly);
        assert!(!needs_seed);
        assert!(matches!(
            observation_rx.recv().await,
            Ok(DaemonObservation::WearLedgerUnreadable {
                path: observed_path,
                read_error,
            }) if observed_path == path && !read_error.is_empty()
        ));
    }

    #[test]
    fn colliding_panel_identities_round_trip_to_distinct_ledgers() {
        let dir = tempfile::tempdir().unwrap();
        let first_raw = "a:b";
        let second_raw = "a/b";
        let first_key = ledger_identity_key(first_raw);
        let second_key = ledger_identity_key(second_raw);
        let first_identity = WearIdentity {
            key: first_key.clone(),
            display_name: "first".into(),
            config_display_id: None,
        };
        let second_identity = WearIdentity {
            key: second_key.clone(),
            display_name: "second".into(),
            config_display_id: None,
        };
        let mut first = WearLedger::new(first_identity.clone(), PanelType::Unknown, 1, 1, 0);
        first.attribute_uniform(Duration::from_secs(3600), 0.25);
        let mut second = WearLedger::new(second_identity.clone(), PanelType::Unknown, 1, 1, 0);
        second.attribute_uniform(Duration::from_secs(7200), 0.75);

        persist_ledger(dir.path(), &first_key, &first).unwrap();
        persist_ledger(dir.path(), &second_key, &second).unwrap();

        let first_loaded = load_or_create_ledger(
            dir.path(),
            &first_key,
            &sanitize_identity_key(first_raw),
            first_identity,
            PanelType::Unknown,
            1,
            1,
            1,
            &ObservationHub::new(1),
        );
        let second_loaded = load_or_create_ledger(
            dir.path(),
            &second_key,
            &sanitize_identity_key(second_raw),
            second_identity,
            PanelType::Unknown,
            1,
            1,
            1,
            &ObservationHub::new(1),
        );

        assert_ne!(first_key, second_key);
        assert_eq!(first_loaded.ledger.total_on_hours, first.total_on_hours);
        assert_eq!(second_loaded.ledger.total_on_hours, second.total_on_hours);
        assert!(dir.path().join(format!("wear-{first_key}.json")).exists());
        assert!(dir.path().join(format!("wear-{second_key}.json")).exists());
    }

    #[test]
    fn legacy_ledger_is_adopted_and_renamed_without_losing_data() {
        let dir = tempfile::tempdir().unwrap();
        let raw_identity = "a:b";
        let canonical_key = ledger_identity_key(raw_identity);
        let legacy_key = sanitize_identity_key(raw_identity);
        let legacy_identity = WearIdentity {
            key: legacy_key.clone(),
            display_name: "mon".into(),
            config_display_id: None,
        };
        let mut legacy = WearLedger::new(legacy_identity, PanelType::Unknown, 1, 1, 0);
        legacy.attribute_uniform(Duration::from_secs(3600), 0.5);
        persist_ledger(dir.path(), &legacy_key, &legacy).unwrap();
        let original = std::fs::read(dir.path().join(format!("wear-{legacy_key}.json"))).unwrap();

        let current_identity = WearIdentity {
            key: canonical_key.clone(),
            display_name: "mon".into(),
            config_display_id: None,
        };
        let loaded = load_or_create_ledger(
            dir.path(),
            &canonical_key,
            &legacy_key,
            current_identity,
            PanelType::Unknown,
            1,
            1,
            1,
            &ObservationHub::new(1),
        );

        assert!(!loaded.needs_seed);
        assert!(!loaded.persist_readonly);
        assert_eq!(loaded.ledger.total_on_hours, legacy.total_on_hours);
        assert_eq!(
            std::fs::read(dir.path().join(format!("wear-{canonical_key}.json"))).unwrap(),
            original
        );
        assert!(!dir.path().join(format!("wear-{legacy_key}.json")).exists());
        assert!(
            dir.path()
                .join(format!("wear-{legacy_key}.json.migrated"))
                .exists()
        );
    }

    /// Issue #210 (sweep-2 Task 15): non-screensaver wear attribution must
    /// source its span from a monotonic Instant, not the wall-clock epoch.
    /// A backward wall-clock step (NTP correction, suspend-resume) must
    /// never zero or corrupt the attributed span — the monotonic timer
    /// advances regardless of what the OS clock does.
    ///
    /// RED: feed tick boundaries 60 MONOTONIC seconds apart while the wall
    /// epoch moves BACKWARD 300s; assert 60s attribution AND that the
    /// non-increasing wall timestamp does not erase wear.
    #[test]
    fn wear_tracker_backward_clock() {
        let display = DisplayId("mon".into());
        let cfg = WearConfig::default();
        let mut ledger = fresh_ledger(&display, 1000);
        // The wall-clock last-sample anchor is set to epoch 1000.
        ledger.last_sample_at_epoch_s = Some(1000);
        let mut state = TrackerState::default();
        state.ledgers.insert(display.clone(), ledger);

        // 60s of monotonic time has elapsed since the previous tick...
        state.last_tick_at = Some(
            Instant::now()
                .checked_sub(Duration::from_secs(60))
                .expect("Instant::now() must be at least 60s past epoch"),
        );
        // ...while the wall epoch moved BACKWARD 300s (NTP step or
        // suspend-resume) — `now_epoch_s = 700` is *before* the stored
        // `last_sample_at_epoch_s = 1000`.
        let now_epoch_s = 700_u64;

        let snapshot = snapshot_with(&display, "active", None);
        let mut samples = HashMap::new();
        samples.insert(
            display.clone(),
            Some(PanelState {
                power: None,
                brightness: Some(100),
            }),
        );

        let actions = tick(
            &mut state,
            &snapshot,
            &samples,
            &cfg,
            now_epoch_s,
            Duration::from_secs(60),
            None,
            None,
            &HashMap::new(),
        );
        let (span, _) = find_attribute(&actions, &display).expect("Attribute action");
        assert_eq!(
            span,
            Duration::from_secs(60),
            "backward wall clock must not erase the monotonic wear span \
             (issue #210: span was {span:?}, expected 60s)",
        );
    }
}
