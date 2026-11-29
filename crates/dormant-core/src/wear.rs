//! Pure wear model — no I/O; the tracker in dormantd owns files.
//!
//! [`WearLedger`] tracks per-cell on-time (weighted by brightness) across a
//! coarse grid overlaid on a panel, so callers can render a heat map and
//! reason about uneven burn-in risk. Everything here is pure data + math —
//! reading/writing ledgers to disk, sampling [`crate::traits::PanelState`] on
//! a schedule, and deciding when to persist are all owned by the tracker in
//! `dormantd`.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::traits::PanelState;

/// Current on-disk schema version for [`WearLedger`].
///
/// Bump this whenever a change to `WearLedger`'s shape would break
/// deserialization of an older ledger file; the loader (see the tracker in
/// `dormantd`) branches on this field to decide whether to migrate or reset.
pub const WEAR_SCHEMA_VERSION: u32 = 1;

/// Nanoseconds per hour. The conserved quantity in [`WearLedger::resize_grid`]
/// is an integer nanosecond count, so the `f64` `wear_hours` are round-tripped
/// through this value rather than through arbitrary `f64` multiplication.
const NANOS_PER_HOUR: f64 = 3_600_000_000_000.0;

/// Attribution method used for a published wear observation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WearAttributionMode {
    /// Brightness-weighted attribution spread uniformly across the panel.
    #[default]
    Uniform,
    /// Luma-weighted attribution from an active screen sample.
    Sampled,
}

/// Lifecycle state of active wear sampling, without consent secrets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WearSamplingState {
    /// Sampling is disabled by configuration.
    Disabled,
    /// Sampling needs an explicit consent grant.
    NeedsConsent,
    /// The portal consent flow is open.
    ConsentPending,
    /// The sampler is connecting to its capture source.
    Connecting,
    /// Sampling is receiving frames.
    Streaming,
    /// Sampling is unavailable until its configured display returns.
    Suspended,
    /// Sampling is waiting before retrying after capture failures.
    Cooldown,
}

/// Redacted active-sampling status that is safe for portable wire consumers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WearSamplingStatus {
    /// Current sampler lifecycle state.
    pub state: WearSamplingState,
    /// Seconds since the latest successfully captured frame.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_capture_age_s: Option<u64>,
    /// Stable reason for uniform attribution while sampling is degraded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uniform_reason: Option<String>,
    /// Configured display to which the current consent grant is bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_display: Option<String>,
    /// Configured compositor output for the display targeted by this sampler.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compositor_output: Option<String>,
    /// Epoch seconds at which the active consent grant was made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub granted_at_epoch_s: Option<i64>,
    /// Stable, redacted source-gate state for this display: one of
    /// `"matched"`, `"mismatched"`, or `"unknown"`. `None` means the
    /// display carries no gate configuration — the runtime treats the
    /// gate as permanently matched, and the field is elided from the
    /// wire. Wire-compat is preserved: payloads produced before the
    /// field was added deserialize with `source_gate: None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_gate: Option<String>,
}

/// Coarse panel technology classification.
///
/// Used to pick technology-appropriate wear heuristics (e.g. QD-OLED and
/// W-OLED age differently under the same brightness/dwell profile). Falls
/// back to [`PanelType::Unknown`] whenever the identity source can't tell —
/// a missing classification should never block wear tracking.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PanelType {
    /// White-OLED (WRGB) panel.
    Woled,
    /// Quantum-dot OLED panel.
    QdOled,
    /// Panel technology could not be determined.
    #[default]
    Unknown,
}

/// Accumulated wear for a single grid cell.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WearCell {
    /// Brightness-weighted on-hours attributed to this cell.
    pub wear_hours: f64,
}

/// Stable identity for the display a ledger belongs to.
///
/// `key` is the collision-resistant, filesystem- and config-safe form used to
/// key [`WearHandle`] and name ledger files; `display_name` is the
/// human-readable label shown in UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WearIdentity {
    /// Collision-resistant identity key, stable across restarts for the same panel.
    pub key: String,
    /// Human-readable display name.
    pub display_name: String,
    /// The `[displays.*]` config id this ledger is attributed to, when
    /// known.  Absent for ledgers created before this field was added
    /// (v0.1.0 ledgers) or for orphan ledgers with no matching config
    /// display.  The frontend joins on this field first, then falls back
    /// to `display_name` for backward compatibility.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_display_id: Option<String>,
}

/// Per-display wear ledger: a grid of [`WearCell`]s plus bookkeeping.
///
/// Pure data + math — no I/O. The tracker in `dormantd` owns reading,
/// writing, and periodic sampling; this type only knows how to accumulate
/// and reshape wear given the numbers it's handed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WearLedger {
    /// On-disk schema version — see [`WEAR_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// Identity of the display this ledger tracks.
    pub identity: WearIdentity,
    /// Panel technology, if known.
    pub panel_type: PanelType,
    /// Number of grid rows.
    pub grid_rows: u16,
    /// Number of grid columns.
    pub grid_cols: u16,
    /// Row-major grid of per-cell wear, length `grid_rows * grid_cols`.
    pub cells: Vec<WearCell>,
    /// Panel-mean brightness-weighted on-hours: the sum of cell values divided
    /// by the cell count, rather than the sum across cells.
    pub total_on_hours: f64,
    /// Optional operator-supplied prior usage, in hours, seeded at ledger
    /// creation for panels that weren't new when tracking started.
    pub seeded_usage_hours: Option<u32>,
    /// Number of `attribute_uniform` samples applied to this ledger.
    pub sample_count: u64,
    /// Epoch seconds of the most recent sample, if any.
    pub last_sample_at_epoch_s: Option<u64>,
    /// Epoch seconds of the most recent long-dwell observation, if any.
    ///
    /// Observed-only: starts `None` and is never inferred or backfilled.
    pub last_long_dwell_epoch_s: Option<u64>,
    /// Epoch seconds this ledger was created — the "assume-healthy" baseline
    /// advisories are measured relative to.
    pub advisory_baseline_epoch_s: u64,
    /// Source identity keys, baselines, and snapshot digests included in this ledger.
    /// These markers prevent a second merge if a source rename does not finish.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub adopted_sources: Vec<String>,
}

/// Failure to add histories without a schema or grid conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum WearMergeError {
    /// The ledger schemas are different.
    #[error("wear ledger schema mismatch")]
    SchemaMismatch,
    /// The grid dimensions or cell counts are different or invalid.
    #[error("wear ledger grid mismatch")]
    GridMismatch,
    /// The sample count sum is more than its storage range.
    #[error("wear ledger sample count overflow")]
    SampleCountOverflow,
}

/// Failure returned when spatial luma does not match the ledger grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum SpatialAttributionError {
    /// The supplied luma length differs from the ledger cell count.
    #[error("spatial luma length mismatch: expected {expected}, got {actual}")]
    LengthMismatch {
        /// Required number of luma cells.
        expected: usize,
        /// Supplied number of luma cells.
        actual: usize,
    },
}

/// Build a (rows+1) x (cols+1) 2D prefix sum of the old-grid nanoseconds.
/// Indexing convention: `prefix[r * (cols+1) + c]` is the sum of cells
/// `[0, r) x [0, c)`. Row-major; no second pass needed.
fn build_old_prefix(old_nanos: &[u64], old_rows: usize, old_cols: usize) -> Vec<u128> {
    let stride = old_cols + 1;
    let mut prefix = vec![0_u128; (old_rows + 1) * stride];
    for old_r in 0..old_rows {
        let mut row_sum = 0_u128;
        for old_c in 0..old_cols {
            row_sum += u128::from(old_nanos[old_r * old_cols + old_c]);
            prefix[(old_r + 1) * stride + old_c + 1] = prefix[old_r * stride + old_c + 1] + row_sum;
        }
    }
    prefix
}

/// Largest-remainder Hamilton selection: distribute the integer remainders
/// from the `(old_total_nanos - floor_total)` step to the cells with the
/// largest fractional remainders. Tie-breaks by ascending cell index (the
/// second pass is row-major), so the choice is deterministic across runs.
///
/// # Panics
///
/// Panics if `remainder_count >= new_count`. The math guarantees this for
/// any non-corrupted input (`sum(fractional_remainders) == new_count *
/// remainder_count` and each remainder is `< new_count`), so the panic
/// indicates either u128 overflow or an internal logic bug, not a caller
/// error.
#[allow(
    clippy::cast_possible_truncation,
    reason = "usize fits in u128 for u16-bounded grid counts"
)]
fn hamilton_distribute(
    new_nanos: &mut [u128],
    fractional_remainders: &[u128],
    old_total_nanos: u128,
    floor_total: u128,
    new_count: usize,
) {
    let remainder_count = (old_total_nanos - floor_total) as usize;
    assert!(
        remainder_count < new_count,
        "Hamilton remainder must be smaller than the destination cell count"
    );
    if remainder_count == 0 {
        return;
    }
    // Bucketing the shared-denominator remainders keeps selection O(cells).
    // The second pass is row-major, so equal remainders go to the lowest
    // cell indices first rather than depending on an unstable sort order.
    let mut frequencies = vec![0_usize; new_count];
    for &remainder in fractional_remainders {
        frequencies[remainder as usize] += 1;
    }

    let mut strictly_larger = 0;
    let mut cutoff = 0;
    for remainder in (0..new_count).rev() {
        if strictly_larger + frequencies[remainder] >= remainder_count {
            cutoff = remainder;
            break;
        }
        strictly_larger += frequencies[remainder];
    }

    let mut cutoff_slots = remainder_count - strictly_larger;
    for (index, &remainder) in fractional_remainders.iter().enumerate() {
        let remainder = remainder as usize;
        if remainder > cutoff {
            new_nanos[index] += 1;
        } else if remainder == cutoff && cutoff_slots != 0 {
            new_nanos[index] += 1;
            cutoff_slots -= 1;
        }
    }
    debug_assert_eq!(cutoff_slots, 0);
}

/// Convert the integer new-nanoseconds vector back into `WearCell`s, and
/// set the last cell to absorb the conversion residual so the f64 cell sum
/// is as close to `old_sum` as `f64::sum` allows. The last cell is clamped
/// to a non-negative value: the alternative (allowing a sub-picosecond
/// negative) would persist a value the ledger's own invariants reject, and
/// every reader (`heat_map`, webui normalizers) already clamps to >= 0.
#[allow(
    clippy::cast_precision_loss,
    reason = "u128 nanoseconds divide by 1e12, losing only the 24 bits below the hour; the fudge step handles the residual"
)]
fn rebuild_wear_cells(new_nanos: &[u128], old_sum: f64) -> Vec<WearCell> {
    let mut cells: Vec<WearCell> = new_nanos
        .iter()
        .map(|&nanos| WearCell {
            wear_hours: nanos as f64 / NANOS_PER_HOUR,
        })
        .collect();
    if let Some(last_index) = cells.len().checked_sub(1) {
        let prefix_sum: f64 = cells[..last_index].iter().map(|cell| cell.wear_hours).sum();
        // f64::sum is order-dependent; deriving the last cell from the same
        // prefix order keeps the residual within 1 ULP. The clamp trades
        // exact f64 sum (which Sterbenz only guarantees when the last cell
        // is <= half the total) for non-negativity: the residual is bounded
        // by new_cells.len() * 0.5 ns (~1.4e-13 h at 64x64).
        let residual = old_sum - prefix_sum;
        cells[last_index].wear_hours = residual.max(0.0);
    }
    cells
}

/// Apportion old-grid nanoseconds over a new grid using the area-weighted
/// prefix-sum integral (each new cell's numerator is a `u128` integer) and
/// Hamilton (largest-remainder) selection. Returns integer nanoseconds; the
/// caller rebuilds the `f64` cell vector via [`rebuild_wear_cells`].
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "f64 wear is intentionally quantized to bounded nanoseconds; the conversion to usize and u128 is exact for u16 grid dimensions"
)]
fn apportion_nanos(
    old_nanos: &[u64],
    old_rows: usize,
    old_cols: usize,
    new_rows: usize,
    new_cols: usize,
) -> Vec<u128> {
    let new_count = new_rows * new_cols;
    let new_count_u = u128::from(new_rows as u32) * u128::from(new_cols as u32);
    let prefix = build_old_prefix(old_nanos, old_rows, old_cols);
    let prefix_at = |row: usize, col: usize| prefix[row * (old_cols + 1) + col];
    let old_total_nanos = prefix_at(old_rows, old_cols);

    // Every cumulative area integral has `new_count` as a shared denominator.
    // Full source cells contribute `new_count` numerator units; the boundary
    // row and column contribute exact integer fractions of that denominator.
    let cumulative_numerator = |new_row_edge: usize, new_col_edge: usize| -> u128 {
        let row_scaled = new_row_edge * old_rows;
        let full_rows = row_scaled / new_rows;
        let row_fraction = row_scaled % new_rows;
        let col_scaled = new_col_edge * old_cols;
        let full_cols = col_scaled / new_cols;
        let col_fraction = col_scaled % new_cols;

        let mut total = prefix_at(full_rows, full_cols) * new_count_u;
        if col_fraction != 0 {
            let column_sum = prefix_at(full_rows, full_cols + 1) - prefix_at(full_rows, full_cols);
            total += column_sum
                * u128::from(new_rows as u32)
                * u128::from(u32::try_from(col_fraction).expect("u16-bounded fraction"));
        }
        if row_fraction != 0 {
            let row_sum = prefix_at(full_rows + 1, full_cols) - prefix_at(full_rows, full_cols);
            total += row_sum
                * u128::from(u32::try_from(row_fraction).expect("u16-bounded fraction"))
                * u128::from(new_cols as u32);
        }
        if row_fraction != 0 && col_fraction != 0 {
            let corner = u128::from(old_nanos[full_rows * old_cols + full_cols]);
            total += corner
                * u128::from(u32::try_from(row_fraction).expect("u16-bounded fraction"))
                * u128::from(u32::try_from(col_fraction).expect("u16-bounded fraction"));
        }
        total
    };

    let mut new_nanos = Vec::with_capacity(new_count);
    let mut fractional_remainders = Vec::with_capacity(new_count);
    let mut floor_total = 0_u128;
    for new_r in 0..new_rows {
        for new_c in 0..new_cols {
            let right_strip =
                cumulative_numerator(new_r + 1, new_c + 1) - cumulative_numerator(new_r, new_c + 1);
            let left_strip =
                cumulative_numerator(new_r + 1, new_c) - cumulative_numerator(new_r, new_c);
            let numerator = right_strip - left_strip;
            let floor = numerator / new_count_u;
            floor_total += floor;
            new_nanos.push(floor);
            fractional_remainders.push(numerator % new_count_u);
        }
    }

    hamilton_distribute(
        &mut new_nanos,
        &fractional_remainders,
        old_total_nanos,
        floor_total,
        new_count,
    );
    new_nanos
}

impl WearLedger {
    /// Create a new, all-zero ledger for `identity` with a `rows` × `cols`
    /// grid, baselined at `now_epoch_s`.
    #[must_use]
    pub fn new(
        identity: WearIdentity,
        panel_type: PanelType,
        rows: u16,
        cols: u16,
        now_epoch_s: u64,
    ) -> Self {
        let cell_count = usize::from(rows) * usize::from(cols);
        Self {
            schema_version: WEAR_SCHEMA_VERSION,
            identity,
            panel_type,
            grid_rows: rows,
            grid_cols: cols,
            cells: vec![WearCell { wear_hours: 0.0 }; cell_count],
            total_on_hours: 0.0,
            seeded_usage_hours: None,
            sample_count: 0,
            last_sample_at_epoch_s: None,
            last_long_dwell_epoch_s: None,
            advisory_baseline_epoch_s: now_epoch_s,
            adopted_sources: Vec::new(),
        }
    }

    /// Add disjoint recorded history. Keep the destination identity.
    /// Prior usage is a panel counter snapshot. Keep the largest known value.
    /// Keep the earliest advisory baseline and the latest sample and long-dwell timestamps.
    ///
    /// # Errors
    /// An error does not change this ledger.
    /// The result is an error if schemas or grids are different, a cell count is
    /// invalid, or the sample count sum overflows.
    pub fn merge(&mut self, source: &Self) -> Result<(), WearMergeError> {
        if self.schema_version != source.schema_version {
            return Err(WearMergeError::SchemaMismatch);
        }
        let count = usize::from(self.grid_rows) * usize::from(self.grid_cols);
        if self.grid_rows != source.grid_rows
            || self.grid_cols != source.grid_cols
            || count == 0
            || self.cells.len() != count
            || source.cells.len() != count
        {
            return Err(WearMergeError::GridMismatch);
        }
        let samples = self
            .sample_count
            .checked_add(source.sample_count)
            .ok_or(WearMergeError::SampleCountOverflow)?;
        for (cell, added) in self.cells.iter_mut().zip(&source.cells) {
            cell.wear_hours += added.wear_hours;
        }
        self.total_on_hours += source.total_on_hours;
        self.sample_count = samples;
        self.seeded_usage_hours = self.seeded_usage_hours.max(source.seeded_usage_hours);
        self.last_sample_at_epoch_s = self
            .last_sample_at_epoch_s
            .max(source.last_sample_at_epoch_s);
        self.last_long_dwell_epoch_s = self
            .last_long_dwell_epoch_s
            .max(source.last_long_dwell_epoch_s);
        self.advisory_baseline_epoch_s = self
            .advisory_baseline_epoch_s
            .min(source.advisory_baseline_epoch_s);
        if self.panel_type == PanelType::Unknown {
            self.panel_type = source.panel_type;
        }
        for key in &source.adopted_sources {
            if !self.adopted_sources.contains(key) {
                self.adopted_sources.push(key.clone());
            }
        }
        Ok(())
    }

    /// Attribute `span` of uniform on-time, weighted by `brightness_norm`
    /// (clamped to `0.0..=1.0`), to every cell in the grid and to the
    /// running total.
    ///
    /// "Uniform" because this models content that lights the whole panel
    /// evenly (desktop UI, full-screen video); per-region attribution is a
    /// later extension.
    pub fn attribute_uniform(&mut self, span: Duration, brightness_norm: f64) {
        let n = finite_clamp(brightness_norm);
        let h = span.as_secs_f64() / 3600.0 * n;
        for c in &mut self.cells {
            c.wear_hours += h;
        }
        self.total_on_hours += h;
        self.sample_count += 1;
    }

    /// Attribute a spatial luma sample while preserving the ledger shape.
    ///
    /// # Errors
    ///
    /// Returns [`SpatialAttributionError::LengthMismatch`] when `luma` does
    /// not have one value for every ledger cell; no state is changed then.
    /// Non-finite brightness and luma values are treated as zero before the
    /// finite values are clamped to `0.0..=1.0`.
    #[allow(
        clippy::cast_precision_loss,
        reason = "ledger grids are u16-sized; conversion is exact for supported dimensions"
    )]
    pub fn attribute_spatial(
        &mut self,
        span: Duration,
        brightness_norm: f64,
        luma: &[f32],
    ) -> Result<(), SpatialAttributionError> {
        if luma.len() != self.cells.len() {
            return Err(SpatialAttributionError::LengthMismatch {
                expected: self.cells.len(),
                actual: luma.len(),
            });
        }
        let brightness = finite_clamp(brightness_norm);
        let span_hours = span.as_secs_f64() / 3600.0;
        let mut total = 0.0;
        for (cell, value) in self.cells.iter_mut().zip(luma) {
            let contribution = span_hours * brightness * finite_clamp(f64::from(*value));
            cell.wear_hours += contribution;
            total += contribution;
        }
        if !self.cells.is_empty() {
            let cell_count = u32::try_from(self.cells.len()).unwrap_or(u32::MAX);
            self.total_on_hours += total / f64::from(cell_count);
        }
        self.sample_count += 1;
        Ok(())
    }

    /// Zero-max normalized wear per cell, in row-major order, each in
    /// `0.0..=1.0`.
    ///
    /// Divides each cell by the **maximum** cell value rather than the
    /// min-max range — a uniformly-worn panel (`min == max > 0`) would
    /// otherwise collapse to all-zero heat (issue #108), indistinguishable
    /// from a fresh / unsampled ledger.
    ///
    /// Only an all-zero grid (`max <= 0.0`) yields all-zero heat; that
    /// is the genuine "no data" case, not a uniform one.
    #[must_use]
    #[allow(
        clippy::cast_possible_truncation,
        reason = "heat_map is a display-precision output (0.0..=1.0); f64->f32 narrowing here is intentional, not an accumulator"
    )]
    pub fn heat_map(&self) -> Vec<f32> {
        let max = self
            .cells
            .iter()
            .map(|c| c.wear_hours)
            .fold(0.0_f64, f64::max);
        if max <= 0.0 {
            return vec![0.0; self.cells.len()];
        }
        self.cells
            .iter()
            .map(|c| (c.wear_hours / max) as f32)
            .collect()
    }

    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        clippy::cast_sign_loss,
        reason = "f64 wear is intentionally quantized to bounded nanoseconds; the f64->u64 cast clamps the residual to zero"
    )]
    /// Resize the grid to `rows` x `cols`, redistributing existing wear by
    /// spatial density rather than flattening the total evenly.
    ///
    /// Each old cell is treated as a unit-area rectangle holding a uniform
    /// wear density (`wear_hours` per unit area); the new grid is laid over
    /// the same `[0, 1] x [0, 1]` unit-normalized rectangle and each new
    /// cell's wear is the area-weighted overlap integral against every old
    /// cell it intersects.
    ///
    /// # Conservation invariant
    ///
    /// The conserved quantity is the integer nanosecond total, and is exact
    /// (Hamilton's largest-remainder guarantee + a full-sum assert). The
    /// f64 cell sum is then reconstructed from the integer vector; it
    /// matches the pre-resize sum to within 1 ULP of `f64` (the difference
    /// is the sub-nanosecond residual absorbed by the last cell, which is
    /// clamped to non-negative). The wear ledger is the product's core
    /// data asset, and a config edit that silently drops sub-hour units on
    /// every resize violates conservation (issue #196 / swarm P2-6).
    pub fn resize_grid(&mut self, rows: u16, cols: u16) {
        let old_rows = usize::from(self.grid_rows);
        let old_cols = usize::from(self.grid_cols);
        let new_rows = usize::from(rows);
        let new_cols = usize::from(cols);

        if old_rows == 0 || old_cols == 0 || new_rows == 0 || new_cols == 0 {
            self.grid_rows = rows;
            self.grid_cols = cols;
            self.cells = vec![WearCell { wear_hours: 0.0 }; new_rows * new_cols];
            // An empty grid has no cell in which prior wear can be represented.
            self.total_on_hours = 0.0;
            return;
        }
        if old_rows == new_rows && old_cols == new_cols {
            return;
        }

        let old_sum: f64 = self.cells.iter().map(|cell| cell.wear_hours).sum();
        let old_nanos: Vec<u64> = self
            .cells
            .iter()
            .map(|cell| (cell.wear_hours * NANOS_PER_HOUR).round() as u64)
            .collect();
        let new_nanos = apportion_nanos(&old_nanos, old_rows, old_cols, new_rows, new_cols);
        let new_cells = rebuild_wear_cells(&new_nanos, old_sum);

        self.grid_rows = rows;
        self.grid_cols = cols;
        self.cells = new_cells;
    }
}

/// Normalize a controller's native brightness readback to `0.0..=1.0` given
/// `native_max` (the controller's top-of-scale value, e.g. `100` for DDC/CI,
/// `50` for Samsung port-1516). Falls back to `fallback` when the panel has
/// no brightness readback at all; always clamped to `0.0..=1.0`.
#[must_use]
pub fn brightness_norm(panel: &PanelState, native_max: u16, fallback: f64) -> f64 {
    panel
        .brightness
        .map_or(fallback, |b| f64::from(b) / f64::from(native_max))
        .clamp(0.0, 1.0)
}

fn finite_clamp(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Shared, lock-guarded map of wear ledgers keyed by config `DisplayId`
/// string, handed to whichever components (tracker, IPC handlers) need
/// concurrent read/write access to live ledgers.
pub type WearHandle = Arc<RwLock<HashMap<String, WearLedger>>>;

/// Seconds elapsed since the "effective dwell reference point":
/// `now - max(last_long_dwell_epoch_s.unwrap_or(0), advisory_baseline_epoch_s)`.
///
/// This is the single source of truth for the compensation-advisory
/// formula — both [`advisory_active`] and [`hours_since_effective_dwell`]
/// are defined in terms of it, and both `dormantd::wear_tracker::tick` and
/// `dormant_web::routes::wear::summarize` call through here instead of
/// each independently re-deriving the arithmetic (see review finding W1 —
/// the two crates used to duplicate this formula with no shared
/// implementation and no cross-crate test proving they agreed).
fn seconds_since_effective_dwell(
    last_long_dwell_epoch_s: Option<u64>,
    advisory_baseline_epoch_s: u64,
    now_epoch_s: u64,
) -> u64 {
    let observed = last_long_dwell_epoch_s.unwrap_or(0);
    let reference = observed.max(advisory_baseline_epoch_s);
    now_epoch_s.saturating_sub(reference)
}

/// Whole hours since the effective dwell reference point — see
/// `seconds_since_effective_dwell` above. Shared by the daemon's
/// `CompensationAdvisory` event (`hours_since_long_dwell`) and the web
/// `WearSummary::hours_since_long_dwell` field, so both are always
/// computed the same way.
#[must_use]
pub fn hours_since_effective_dwell(
    last_long_dwell_epoch_s: Option<u64>,
    advisory_baseline_epoch_s: u64,
    now_epoch_s: u64,
) -> u64 {
    seconds_since_effective_dwell(
        last_long_dwell_epoch_s,
        advisory_baseline_epoch_s,
        now_epoch_s,
    ) / 3600
}

/// `true` once longer than `advisory_after` has elapsed since the
/// effective dwell reference point (see `seconds_since_effective_dwell`
/// above).
///
/// The single shared advisory-latch condition: `dormantd::wear_tracker::tick`
/// uses it to decide when to fire `TrackerAction::EmitAdvisory` (latched —
/// only fires once per dwell-reset cycle, latch state lives in the
/// tracker), and `dormant_web::routes::wear::summarize` uses it to
/// recompute the `advisory` flag statelessly on every `GET /api/wear`
/// request, independent of whether the client saw the WS event. A future
/// change to the formula (e.g. a v2 tweak) only has to happen here for
/// both call sites to follow.
#[must_use]
pub fn advisory_active(
    last_long_dwell_epoch_s: Option<u64>,
    advisory_baseline_epoch_s: u64,
    advisory_after: Duration,
    now_epoch_s: u64,
) -> bool {
    seconds_since_effective_dwell(
        last_long_dwell_epoch_s,
        advisory_baseline_epoch_s,
        now_epoch_s,
    ) > advisory_after.as_secs()
}

/// Sanitize an arbitrary identity string (e.g. a DDC EDID digest or a
/// Samsung IP) into a key safe for filenames and config: lowercased,
/// restricted to `[a-z0-9._-]`, every other character replaced with `-`,
/// truncated to at most 64 characters.
#[must_use]
pub fn sanitize_identity_key(key: &str) -> String {
    let sanitized: String = key
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    sanitized.chars().take(64).collect()
}

/// Encode a full panel identity into a filename-safe, injective ledger key.
///
/// The legacy [`sanitize_identity_key`] form is lossy: disallowed characters
/// collapse to `-`, and long identities are truncated. Hex-encoding the UTF-8
/// bytes preserves every distinction while keeping the result portable across
/// filesystems.
#[must_use]
pub fn ledger_identity_key(identity: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(3 + identity.len() * 2);
    encoded.push_str("id-");
    for byte in identity.as_bytes() {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    encoded
}

/// Identify one source snapshot, not all future history at the same path.
/// SHA-256 keeps the marker bounded without changes to source files.
#[must_use]
pub fn ledger_adoption_key(source_key: &str, contents: &[u8]) -> String {
    format!("{source_key}:{:x}", Sha256::digest(contents))
}

#[cfg(test)]
#[allow(
    clippy::float_cmp,
    reason = "test literals are exact by construction (0.0 baseline, min/max-normalized 0.0/0.5/1.0) — no accumulated float error to tolerate"
)]
mod tests {
    use super::*;
    use crate::traits::PanelState;
    use std::time::Duration;

    fn ident() -> WearIdentity {
        WearIdentity {
            key: "ddc:AOC:AG326UZD:XK2R9JA000013".into(),
            display_name: "monitor".into(),
            config_display_id: None,
        }
    }

    #[test]
    fn new_ledger_zero_grid_and_baseline() {
        let l = WearLedger::new(ident(), PanelType::QdOled, 9, 16, 1_000);
        assert_eq!(l.schema_version, WEAR_SCHEMA_VERSION);
        assert_eq!(l.cells.len(), 9 * 16);
        assert!(l.cells.iter().all(|c| c.wear_hours == 0.0));
        assert_eq!(l.total_on_hours, 0.0);
        assert_eq!(l.last_long_dwell_epoch_s, None); // observed-only, starts None
        assert_eq!(l.advisory_baseline_epoch_s, 1_000); // assume-healthy baseline
    }

    #[test]
    fn merge_combines_history_not_panel_counter_snapshots() {
        let mut dest = WearLedger::new(ident(), PanelType::Unknown, 9, 16, 300);
        for (hours, samples, seed, baseline, last) in [
            (127.5, 179_447, Some(1249), 100, Some(400)),
            (9.0, 15_121, Some(2411), 200, Some(600)),
            (61.7, 14_545, None, 150, None),
        ] {
            let mut source = WearLedger::new(ident(), PanelType::QdOled, 9, 16, baseline);
            source.cells.fill(WearCell { wear_hours: hours });
            source.total_on_hours = hours;
            source.sample_count = samples;
            source.seeded_usage_hours = seed;
            source.last_sample_at_epoch_s = last;
            source.last_long_dwell_epoch_s = last;
            dest.merge(&source).unwrap();
        }
        assert_eq!(dest.total_on_hours, 198.2);
        assert!(dest.cells.iter().all(|c| c.wear_hours == 198.2));
        assert_eq!(dest.sample_count, 209_113);
        assert_eq!(dest.seeded_usage_hours, Some(2411));
        assert_eq!(dest.last_sample_at_epoch_s, Some(600));
        assert_eq!(dest.last_long_dwell_epoch_s, Some(600));
        assert_eq!(dest.advisory_baseline_epoch_s, 100);
        assert_eq!(dest.panel_type, PanelType::QdOled);
    }

    #[test]
    fn merge_refuses_schema_and_grid_mismatches_without_changes() {
        let original = WearLedger::new(ident(), PanelType::Unknown, 9, 16, 100);
        for (schema, rows, cols) in [(2, 9, 16), (1, 16, 9), (1, 1, 1)] {
            let mut source = WearLedger::new(ident(), PanelType::QdOled, rows, cols, 200);
            source.schema_version = schema;
            let mut dest = original.clone();
            assert!(dest.merge(&source).is_err());
            assert_eq!(dest, original);
        }
    }

    #[test]
    fn merge_rejects_empty_grids_and_each_shape_mismatch() {
        let valid = WearLedger::new(ident(), PanelType::Unknown, 1, 1, 0);
        let empty = WearLedger::new(ident(), PanelType::Unknown, 1, 0, 0);
        let mut wrong_cell_count = valid.clone();
        wrong_cell_count.cells.clear();
        let mut wrong_columns = valid.clone();
        wrong_columns.grid_cols = 2;
        let mut wrong_rows = valid.clone();
        wrong_rows.grid_rows = 2;
        for (dest, source, case) in [
            (&empty, &empty, "empty grids"),
            (&wrong_cell_count, &valid, "wrong destination cell count"),
            (&valid, &wrong_cell_count, "wrong source cell count"),
            (&valid, &wrong_columns, "different column counts"),
            (&valid, &wrong_rows, "different row counts"),
        ] {
            let mut merged = dest.clone();
            assert!(
                matches!(merged.merge(source), Err(WearMergeError::GridMismatch)),
                "merge must reject {case}"
            );
            assert_eq!(&merged, dest);
        }
    }

    #[test]
    fn merge_preserves_each_adoption_marker_once() {
        let mut dest = WearLedger::new(ident(), PanelType::Unknown, 1, 1, 100);
        let mut source = dest.clone();
        dest.adopted_sources = vec!["config:100:old".into()];
        source.adopted_sources = vec!["config:100:old".into(), "bus:100:new".into()];

        dest.merge(&source).unwrap();

        assert_eq!(
            dest.adopted_sources,
            ["config:100:old", "bus:100:new"],
            "merge must carry forward source history markers without duplicating them"
        );
    }

    #[test]
    fn attribute_uniform_advances_all_cells_and_total() {
        let mut l = WearLedger::new(ident(), PanelType::Unknown, 2, 2, 0);
        l.attribute_uniform(Duration::from_secs(3600), 0.5);
        for c in &l.cells {
            assert!((c.wear_hours - 0.5).abs() < 1e-9);
        }
        assert!((l.total_on_hours - 0.5).abs() < 1e-9);
        assert_eq!(l.sample_count, 1);
    }

    #[test]
    fn attribute_clamps_brightness_norm() {
        let mut l = WearLedger::new(ident(), PanelType::Unknown, 1, 1, 0);
        l.attribute_uniform(Duration::from_secs(3600), 7.5); // clamped to 1.0
        assert!((l.cells[0].wear_hours - 1.0).abs() < 1e-9);
        l.attribute_uniform(Duration::from_secs(3600), -3.0); // clamped to 0.0
        assert!((l.cells[0].wear_hours - 1.0).abs() < 1e-9);
    }

    #[test]
    fn attribute_uniform_nan_brightness_is_zero() {
        let mut l = WearLedger::new(ident(), PanelType::Unknown, 1, 2, 0);
        l.attribute_uniform(Duration::from_secs(3600), f64::NAN);
        assert!(l.cells.iter().all(|cell| cell.wear_hours == 0.0));
        assert_eq!(l.total_on_hours, 0.0);
        assert_eq!(l.sample_count, 1);
    }

    #[test]
    fn spatial_attribution_multiplies_span_brightness_and_each_cell_luma() {
        let mut l = WearLedger::new(ident(), PanelType::Unknown, 2, 2, 0);
        l.attribute_spatial(Duration::from_secs(3600), 0.5, &[0.2, 0.4, 0.6, 0.8])
            .unwrap();
        let values: Vec<f64> = l.cells.iter().map(|cell| cell.wear_hours).collect();
        for (actual, expected) in values.into_iter().zip([0.1, 0.2, 0.3, 0.4]) {
            assert!((actual - expected).abs() < 1e-6);
        }
        assert!((l.total_on_hours - 0.25).abs() < 1e-6);
        assert_eq!(l.sample_count, 1);
    }

    #[test]
    fn spatial_attribution_rejects_length_mismatch_without_mutation() {
        let mut l = WearLedger::new(ident(), PanelType::Unknown, 2, 2, 0);
        let before = l.clone();
        assert!(matches!(
            l.attribute_spatial(Duration::from_secs(3600), 0.5, &[1.0]),
            Err(SpatialAttributionError::LengthMismatch { .. })
        ));
        assert_eq!(l, before);
    }

    #[test]
    fn spatial_attribution_zero_luma_increments_sample_but_not_wear() {
        let mut l = WearLedger::new(ident(), PanelType::Unknown, 1, 2, 0);
        l.attribute_spatial(Duration::from_secs(3600), 1.0, &[0.0, 0.0])
            .unwrap();
        assert!(l.cells.iter().all(|cell| cell.wear_hours == 0.0));
        assert_eq!(l.total_on_hours, 0.0);
        assert_eq!(l.sample_count, 1);
    }

    #[test]
    fn heat_map_min_max_normalized_and_flat_grid_defined() {
        let mut l = WearLedger::new(ident(), PanelType::Unknown, 1, 3, 0);
        l.cells[0].wear_hours = 0.0;
        l.cells[1].wear_hours = 5.0;
        l.cells[2].wear_hours = 10.0;
        assert_eq!(l.heat_map(), vec![0.0, 0.5, 1.0]);
        // all-equal grid: defined flat output (0.0 everywhere), not NaN
        let flat = WearLedger::new(ident(), PanelType::Unknown, 1, 3, 0);
        assert_eq!(flat.heat_map(), vec![0.0, 0.0, 0.0]);
    }

    // ── T11 (#108): zero-max normalization ──────────────────────────────────
    //
    // Issue #108: the wear heat map used min-max normalization, so a
    // uniformly-worn panel (`min == max`) collapsed to all-zero heat —
    // indistinguishable from a panel with no recorded exposure at all.
    // The fix divides by the maximum cell hours instead of the range:
    //
    //   - uniform non-zero exposure  → every cell at 1.0 (visible hot map)
    //   - all-zero grid             → every cell at 0.0 (no data)
    //   - varied grid starting at 0 → same scale as the old min-max form
    //
    // Only an all-zero grid yields all-zero heat; that case is the "no
    // data" signal, not a uniform one.

    #[test]
    fn heat_map_uniform_non_zero_returns_all_ones() {
        // A panel that has uniformly accumulated the same on-hours in
        // every cell must NOT read as flat grey / zero heat — that would
        // be indistinguishable from a fresh ledger with no samples.
        let mut l = WearLedger::new(ident(), PanelType::QdOled, 1, 3, 0);
        l.cells[0].wear_hours = 2.0;
        l.cells[1].wear_hours = 2.0;
        l.cells[2].wear_hours = 2.0;
        assert_eq!(l.heat_map(), vec![1.0, 1.0, 1.0]);
    }

    #[test]
    fn heat_map_zero_max_matches_min_max_for_grids_starting_at_zero() {
        // When `min == 0`, zero-max and min-max produce the same
        // scale — this pins the contract that the fix is behavior-
        // preserving for already-visible (varied) grids.
        let mut l = WearLedger::new(ident(), PanelType::Unknown, 1, 3, 0);
        l.cells[0].wear_hours = 0.0;
        l.cells[1].wear_hours = 2.0;
        l.cells[2].wear_hours = 4.0;
        assert_eq!(l.heat_map(), vec![0.0, 0.5, 1.0]);
    }

    #[test]
    fn heat_map_all_zero_grid_returns_all_zero() {
        // A fresh / unsampled ledger is the genuine "no data" case and
        // must keep reading as zero heat, not as a uniform 1.0 panel.
        let l = WearLedger::new(ident(), PanelType::Unknown, 1, 2, 0);
        assert_eq!(l.heat_map(), vec![0.0, 0.0]);
    }

    #[test]
    fn brightness_norm_scales_and_falls_back() {
        let ddc = PanelState {
            power: None,
            brightness: Some(80),
        };
        assert!((brightness_norm(&ddc, 100, 0.5) - 0.8).abs() < 1e-9);
        let samsung = PanelState {
            power: None,
            brightness: Some(25),
        };
        assert!((brightness_norm(&samsung, 50, 0.5) - 0.5).abs() < 1e-9);
        let none = PanelState::default();
        assert!((brightness_norm(&none, 100, 0.42) - 0.42).abs() < 1e-9);
    }

    #[test]
    fn resize_grid_conserves_total() {
        let mut l = WearLedger::new(ident(), PanelType::Unknown, 2, 2, 0);
        l.attribute_uniform(Duration::from_secs(7200), 1.0); // 2.0 total
        let before = l.total_on_hours;
        l.resize_grid(4, 4);
        assert_eq!(l.cells.len(), 16);
        assert!((l.total_on_hours - before).abs() < 1e-9);
        assert_eq!((l.grid_rows, l.grid_cols), (4, 4));
    }

    #[test]
    fn hamilton_gives_extra_nanoseconds_to_the_largest_remainders_in_row_order() {
        let mut nanos = [10; 4];
        let distribution = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            hamilton_distribute(&mut nanos, &[3, 2, 2, 1], 42, 40, 4);
        }));
        assert!(
            distribution.is_ok(),
            "distribution must accept two extra nanoseconds across four cells"
        );
        assert_eq!(
            nanos,
            [11, 11, 10, 10],
            "the largest remainder wins first, then the first cell tied at the cutoff"
        );
    }

    #[test]
    fn resize_grid_maps_spatial_density_not_flat_redistribution() {
        // P16 — pins the semantics, not just conservation
        // 1×2 grid with UNEVEN wear: left cell 4.0h, right cell 0.0h.
        let mut l = WearLedger::new(ident(), PanelType::Unknown, 1, 2, 0);
        l.cells[0].wear_hours = 4.0;
        l.total_on_hours = 4.0;
        // Upsample to 1×4: left half's density must land in the two left cells.
        l.resize_grid(1, 4);
        let w: Vec<f64> = l.cells.iter().map(|c| c.wear_hours).collect();
        assert!(
            (w[0] - 2.0).abs() < 1e-9 && (w[1] - 2.0).abs() < 1e-9,
            "left-half density must map to left cells, got {w:?}"
        );
        assert!(
            w[2].abs() < 1e-9 && w[3].abs() < 1e-9,
            "right half had zero wear — flat redistribution would put 1.0 in each cell"
        );
        // Downsample back to 1×2 restores the original split.
        l.resize_grid(1, 2);
        assert!((l.cells[0].wear_hours - 4.0).abs() < 1e-9 && l.cells[1].wear_hours.abs() < 1e-9);
    }

    #[test]
    fn resize_grid_integrates_partial_rows_and_columns() {
        let mut ledger = WearLedger::new(ident(), PanelType::Unknown, 2, 2, 0);
        ledger.cells[3].wear_hours = 9.0;

        let resize = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            ledger.resize_grid(3, 3);
        }));
        assert!(
            resize.is_ok(),
            "resize must accept wear on a lower source row"
        );

        let wear: Vec<_> = ledger.cells.iter().map(|cell| cell.wear_hours).collect();
        assert_eq!(
            wear,
            [0.0, 0.0, 0.0, 0.0, 1.0, 2.0, 0.0, 2.0, 4.0],
            "bottom-right source wear must map to the four overlapping cells"
        );
    }

    #[test]
    fn resize_grid_to_zero_dimension_resets_total() {
        let mut l = WearLedger::new(ident(), PanelType::Unknown, 2, 2, 0);
        l.attribute_uniform(Duration::from_secs(7200), 1.0); // 2.0 total
        l.resize_grid(0, 0);
        assert_eq!(l.cells, Vec::<WearCell>::new());
        assert_eq!(l.total_on_hours, 0.0);
    }

    #[test]
    fn resize_grid_resets_wear_if_either_grid_has_one_zero_dimension() {
        for ((old_rows, old_cols), (rows, cols)) in [
            ((0, 2), (2, 2)),
            ((2, 0), (2, 2)),
            ((2, 2), (0, 2)),
            ((2, 2), (2, 0)),
        ] {
            let mut ledger = WearLedger::new(ident(), PanelType::Unknown, old_rows, old_cols, 0);
            ledger.attribute_uniform(Duration::from_secs(3600), 1.0);
            let resize = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                ledger.resize_grid(rows, cols);
            }));
            assert!(resize.is_ok(), "resize must accept a single zero dimension");
            assert_eq!(
                ledger.total_on_hours, 0.0,
                "a single zero dimension cannot carry prior wear across a resize"
            );
            assert_eq!((ledger.grid_rows, ledger.grid_cols), (rows, cols));
            assert_eq!(ledger.cells.len(), usize::from(rows) * usize::from(cols));
        }
    }

    // ── #196 / P2-6: wear conservation across grid resize ──────────────────
    //
    // The wear ledger is the product's core data asset. A config edit that
    // silently drops sub-hour units on every resize violates the conservation
    // invariant the proptest claims to check — and round-trips (resize
    // A→B→A) leak monotonically, so a single ±1e-6 tolerance masks the
    // systematic drop. These tests pin EXACT sum conservation on
    // representative cases and via proptest.

    fn cell_sum(l: &WearLedger) -> f64 {
        l.cells.iter().map(|c| c.wear_hours).sum()
    }

    #[test]
    fn resize_grid_redistributes_wear_when_only_the_row_count_changes() {
        let mut ledger = WearLedger::new(ident(), PanelType::Unknown, 2, 1, 0);
        ledger.cells[1].wear_hours = 3.0;

        ledger.resize_grid(3, 1);

        assert_eq!(
            (ledger.grid_rows, ledger.grid_cols),
            (3, 1),
            "a row-only config change must resize the ledger"
        );
        let wear: Vec<_> = ledger.cells.iter().map(|cell| cell.wear_hours).collect();
        assert_eq!(wear, [0.0, 1.0, 2.0]);
    }

    #[test]
    fn resize_grid_exact_sum_non_aligned_split() {
        // 1×4 → 1×6 with uniform wear. Each old cell is split across
        // two new cells with fractions 2/3 and 1/3 — `2.0/3.0` is not
        // exactly representable in f64, so the per-cell products
        // accumulate a sub-ULP drift and the reconstructed sum does
        // not equal the original. The fix (Hamilton apportionment
        // over integer nanoseconds, plus a last-cell correction to
        // absorb the f64 conversion error) must close that gap.
        let mut l = WearLedger::new(ident(), PanelType::Unknown, 1, 4, 0);
        l.cells[0].wear_hours = 1.0;
        l.cells[1].wear_hours = 1.0;
        l.cells[2].wear_hours = 1.0;
        l.cells[3].wear_hours = 1.0;
        l.total_on_hours = 1.0;
        let before = cell_sum(&l);
        l.resize_grid(1, 6);
        let after = cell_sum(&l);
        assert_eq!(
            after, before,
            "non-aligned 1x4→1x6 split must exactly conserve sum (was {before}, now {after})"
        );
    }

    #[test]
    fn resize_grid_round_trip_exact_sum() {
        // 1×4 → 1×6 → 1×4 round trip. Any systematic per-resize f64
        // drift accumulates across the two resizes, so the round trip
        // is strictly stricter than either leg alone.
        let mut l = WearLedger::new(ident(), PanelType::Unknown, 1, 4, 0);
        l.cells[0].wear_hours = 1.0;
        l.cells[1].wear_hours = 1.0;
        l.cells[2].wear_hours = 1.0;
        l.cells[3].wear_hours = 1.0;
        l.total_on_hours = 1.0;
        let before = cell_sum(&l);
        l.resize_grid(1, 6);
        l.resize_grid(1, 4);
        let after = cell_sum(&l);
        assert_eq!(
            after, before,
            "1x4→1x6→1x4 round trip must exactly conserve sum (was {before}, now {after})"
        );
    }

    #[test]
    fn serde_round_trip_and_epoch_fields() {
        let mut l = WearLedger::new(ident(), PanelType::QdOled, 9, 16, 123);
        l.last_sample_at_epoch_s = Some(456);
        let json = serde_json::to_string(&l).unwrap();
        assert!(json.contains("\"schema_version\":1"));
        assert!(json.contains("\"qd-oled\""));
        let back: WearLedger = serde_json::from_str(&json).unwrap();
        assert_eq!(back.last_sample_at_epoch_s, Some(456));
        assert_eq!(back.advisory_baseline_epoch_s, 123);
    }

    #[test]
    fn sanitize_identity_key_rules() {
        assert_eq!(
            sanitize_identity_key("ddc:AOC:AG326UZD:XK2R9JA000013"),
            "ddc-aoc-ag326uzd-xk2r9ja000013"
        );
        assert_eq!(
            sanitize_identity_key("samsung:192.0.2.10"),
            "samsung-192.0.2.10"
        );
        let long = "x".repeat(100);
        assert_eq!(sanitize_identity_key(&long).len(), 64);
    }

    #[test]
    fn legacy_identity_key_preserves_underscores() {
        assert_eq!(
            sanitize_identity_key("Panel_1"),
            "panel_1",
            "legacy ledger lookup must preserve underscores from the identity"
        );
    }

    #[test]
    fn ledger_identity_key_is_injective_for_sanitization_collisions() {
        let first = ledger_identity_key("a:b");
        let second = ledger_identity_key("a/b");

        assert_ne!(first, second);
        assert!(first.starts_with("id-"));
        assert!(second.starts_with("id-"));
    }

    #[test]
    fn adoption_marker_keeps_generation_and_sha256_of_exact_source_bytes() {
        assert_eq!(
            ledger_adoption_key("id-6d6f6e:42", b"abc"),
            "id-6d6f6e:42:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            "adoption markers must keep the source key, baseline, and snapshot digest"
        );
    }

    #[test]
    fn future_schema_version_is_detectable() {
        let mut l = WearLedger::new(ident(), PanelType::Unknown, 1, 1, 0);
        l.schema_version = 99;
        let json = serde_json::to_string(&l).unwrap();
        let back: WearLedger = serde_json::from_str(&json).unwrap();
        assert_eq!(back.schema_version, 99); // loader (T7) branches on this — parsing itself succeeds
    }

    // ── W1 review fix: shared advisory formula ─────────────────────────────
    // Single-source-of-truth test for `advisory_active`/
    // `hours_since_effective_dwell` — both `dormantd::wear_tracker::tick`
    // and `dormant_web::routes::wear::summarize` call through these instead
    // of independently re-deriving the arithmetic, so this is the one test
    // that has to hold for both call sites to stay in sync.

    #[test]
    fn advisory_active_false_when_baseline_recent() {
        let now = 1_000_000;
        // Baseline 1h ago, advisory_after = 2h -> not yet advisory.
        assert!(!advisory_active(
            None,
            now - 3600,
            Duration::from_secs(7200),
            now
        ));
    }

    #[test]
    fn advisory_active_true_when_baseline_older_than_advisory_after() {
        let now = 1_000_000;
        // Baseline 2h ago, advisory_after = 1h -> advisory.
        assert!(advisory_active(
            None,
            now - 7200,
            Duration::from_secs(3600),
            now
        ));
    }

    #[test]
    fn advisory_starts_only_after_the_threshold() {
        let baseline = 1_000;
        let threshold = Duration::from_secs(3_600);
        assert!(
            !advisory_active(None, baseline, threshold, baseline + 3_600),
            "advisory must not start at the exact threshold"
        );
        assert!(advisory_active(None, baseline, threshold, baseline + 3_601));
    }

    #[test]
    fn advisory_active_uses_observed_dwell_when_more_recent_than_baseline() {
        let now = 1_000_000;
        let old_baseline = now - 10 * 3600;
        let recent_dwell = now - 30 * 60; // 30 min ago
        // Observed dwell wins over the much-older baseline -> not advisory
        // even though advisory_after is small.
        assert!(!advisory_active(
            Some(recent_dwell),
            old_baseline,
            Duration::from_secs(3600),
            now
        ));
    }

    #[test]
    fn hours_since_effective_dwell_matches_max_of_observed_and_baseline() {
        let now = 1_000_000;
        let old_baseline = now - 10 * 3600;
        let recent_dwell = now - 2 * 3600;
        assert_eq!(
            hours_since_effective_dwell(Some(recent_dwell), old_baseline, now),
            2,
            "a more-recent observed dwell must win over the older baseline"
        );
        assert_eq!(
            hours_since_effective_dwell(None, old_baseline, now),
            10,
            "with no observed dwell, hours are measured from the baseline"
        );
    }

    proptest::proptest! {
        // #196 / P2-6: conservation is on the *sum* of cells (the panel's
        // total recorded on-hours), not on `total_on_hours` (which is the
        // per-cell mean and which `resize_grid` intentionally does not
        // rewrite). The previous ±1e-6 tolerance on `total_on_hours` was
        // a tautology — `resize_grid` leaves that field untouched — and
        // also masked the systematic f64 drop in the cell-sum path. The
        // invariant we actually need is sum(cells) is preserved exactly.
        #[test]
        fn resize_conserves_sum_prop(r1 in 1u16..12, c1 in 1u16..12, r2 in 1u16..12, c2 in 1u16..12, hours in 0.0f64..1000.0) {
            let mut l = WearLedger::new(ident(), PanelType::Unknown, r1, c1, 0);
            l.attribute_uniform(Duration::from_secs_f64(hours * 3600.0), 1.0);
            let before: f64 = l.cells.iter().map(|c| c.wear_hours).sum();
            l.resize_grid(r2, c2);
            let after: f64 = l.cells.iter().map(|c| c.wear_hours).sum();
            proptest::prop_assert_eq!(after, before);
        }
    }

    // ── redacted source-gate field ───────────────────────────────────────────
    //
    // `source_gate` is the redacted string form of the TV-attribution gate
    // (`"matched"` | `"mismatched"` | `"unknown"`). `None` on the wire means
    // the display carries no gate configuration, NOT "unknown" — a TV-less
    // monitor never reports the gate. The field must be omitted when `None`
    // (no extra key on pre-Task-10 frames) and must default to `None` on
    // legacy payloads that don't carry it (wire-compat for older daemons).

    #[test]
    fn wear_sampling_status_source_gate_defaults_and_round_trips() {
        // Legacy JSON without the field must deserialize with `source_gate: None`.
        let legacy_json = r#"{"state":"streaming","last_capture_age_s":5}"#;
        let legacy: WearSamplingStatus = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(legacy.source_gate, None);
        assert_eq!(legacy.state, WearSamplingState::Streaming);

        // `None` is elided from the serialized wire so the legacy frame shape
        // for a no-gate display is byte-identical to the pre-Task-10 shape.
        let no_gate = WearSamplingStatus {
            state: WearSamplingState::Streaming,
            last_capture_age_s: Some(5),
            uniform_reason: None,
            bound_display: None,
            compositor_output: None,
            granted_at_epoch_s: None,
            source_gate: None,
        };
        let json = serde_json::to_string(&no_gate).unwrap();
        assert!(
            !json.contains("source_gate"),
            "source_gate: None must be elided from the wire, got: {json}"
        );

        // All three stable gate states round-trip.
        for gate in ["matched", "mismatched", "unknown"] {
            let value = WearSamplingStatus {
                state: WearSamplingState::Streaming,
                last_capture_age_s: None,
                uniform_reason: None,
                bound_display: None,
                compositor_output: None,
                granted_at_epoch_s: None,
                source_gate: Some(gate.to_owned()),
            };
            let json = serde_json::to_string(&value).unwrap();
            let expected = format!(r#""source_gate":"{gate}""#);
            assert!(
                json.contains(&expected),
                "{gate} must serialize as {expected}, got: {json}"
            );
            let back: WearSamplingStatus = serde_json::from_str(&json).unwrap();
            assert_eq!(back.source_gate, Some(gate.to_owned()));
        }
    }
}
