//! Dimension-safe, area-preserving resampling for panel grids.

/// Number of rows in the fixed luma ordering grid.
pub const LUMA_GRID_ROWS: u16 = 9;
/// Number of columns in the fixed luma ordering grid.
pub const LUMA_GRID_COLS: u16 = 16;

/// Convert one normalized sRGB channel to linear light.
#[must_use]
pub fn srgb_to_linear(channel: f32) -> f32 {
    if channel <= 0.04045 {
        channel / 12.92
    } else {
        ((channel + 0.055) / 1.055).powf(2.4)
    }
}

/// Calculate Rec. 709 luminance after transfer-function conversion.
#[must_use]
pub fn linear_luma(rgb: [f32; 3]) -> f32 {
    0.2126 * srgb_to_linear(rgb[0])
        + 0.7152 * srgb_to_linear(rgb[1])
        + 0.0722 * srgb_to_linear(rgb[2])
}

/// Errors encountered while reducing a raw RGBA frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GridError {
    /// The frame dimensions cannot describe a valid RGBA buffer.
    InvalidDimensions,
    /// The row stride is shorter than one packed RGBA row.
    InvalidStride {
        /// Minimum packed RGBA row length.
        minimum: usize,
        /// Supplied row length.
        actual: usize,
    },
    /// The buffer length does not match its dimensions and stride.
    InvalidLength {
        /// Buffer length required by the dimensions and stride.
        expected: usize,
        /// Supplied buffer length.
        actual: usize,
    },
    /// The requested output dimensions do not match [`LumaGrid`].
    InvalidOutputDimensions {
        /// Requested output rows.
        rows: u16,
        /// Requested output columns.
        cols: u16,
    },
    /// A source frame was too small to populate every output cell.
    EmptyCell,
    /// Reduction produced a grid that failed its value invariants.
    InvalidGrid,
}

/// Reduce a packed RGBA8 frame to a 16×9 linear-light luma grid.
///
/// The transfer-function constants and Rec. 709 weights are shared with
/// `dormant-render::luma` through [`linear_luma`].
///
/// # Errors
///
/// Returns [`GridError`] when the input buffer, stride, source dimensions, or
/// requested output dimensions are malformed.
#[allow(
    clippy::cast_precision_loss,
    reason = "pixel coordinates are bounded by the supplied u32 dimensions"
)]
#[allow(
    clippy::cast_possible_truncation,
    reason = "the validated normalized luma result is intentionally f32"
)]
pub fn reduce_rgba8_to_luma_grid(
    rgba: &[u8],
    width: u32,
    height: u32,
    stride: usize,
    rows: u16,
    cols: u16,
) -> Result<LumaGrid, GridError> {
    if width == 0 || height == 0 || rows == 0 || cols == 0 {
        return Err(GridError::InvalidDimensions);
    }
    if rows != LUMA_GRID_ROWS || cols != LUMA_GRID_COLS {
        return Err(GridError::InvalidOutputDimensions { rows, cols });
    }
    let minimum_stride = usize::try_from(width)
        .ok()
        .and_then(|width| width.checked_mul(4))
        .ok_or(GridError::InvalidDimensions)?;
    if stride < minimum_stride {
        return Err(GridError::InvalidStride {
            minimum: minimum_stride,
            actual: stride,
        });
    }
    let expected_length = stride
        .checked_mul(usize::try_from(height).map_err(|_| GridError::InvalidDimensions)?)
        .ok_or(GridError::InvalidDimensions)?;
    if rgba.len() != expected_length {
        return Err(GridError::InvalidLength {
            expected: expected_length,
            actual: rgba.len(),
        });
    }

    let cell_count = usize::from(rows) * usize::from(cols);
    let mut sums = vec![0.0_f64; cell_count];
    let mut counts = vec![0_usize; cell_count];
    let width_usize = usize::try_from(width).map_err(|_| GridError::InvalidDimensions)?;
    let height_usize = usize::try_from(height).map_err(|_| GridError::InvalidDimensions)?;
    for y in 0..height_usize {
        for x in 0..width_usize {
            let cell_row = (y as u64 * u64::from(rows) / u64::from(height)) as usize;
            let cell_col = (x as u64 * u64::from(cols) / u64::from(width)) as usize;
            let cell = cell_row * usize::from(cols) + cell_col;
            let offset = y * stride + x * 4;
            let alpha = f32::from(rgba[offset + 3]) / 255.0;
            sums[cell] += f64::from(
                linear_luma([
                    f32::from(rgba[offset]) / 255.0,
                    f32::from(rgba[offset + 1]) / 255.0,
                    f32::from(rgba[offset + 2]) / 255.0,
                ]) * alpha,
            );
            counts[cell] += 1;
        }
    }
    let cells = sums
        .into_iter()
        .zip(counts)
        .map(|(sum, count)| {
            if count == 0 {
                return Err(GridError::EmptyCell);
            }
            Ok((sum / count as f64) as f32)
        })
        .collect::<Result<Vec<_>, _>>()?;
    LumaGrid::new(cells).ok_or(GridError::InvalidGrid)
}

/// A fixed-size, row-major luma grid.
#[derive(Debug, Clone, PartialEq)]
pub struct LumaGrid {
    /// Normalized luma values in row-major order.
    pub cells: Vec<f32>,
}

impl LumaGrid {
    /// Construct a luma grid after checking its fixed dimensions and values.
    ///
    /// Non-finite or out-of-range values reject the whole grid with `None`.
    #[must_use]
    pub fn new(cells: Vec<f32>) -> Option<Self> {
        let expected = usize::from(LUMA_GRID_ROWS) * usize::from(LUMA_GRID_COLS);
        (cells.len() == expected
            && cells
                .iter()
                .all(|value| value.is_finite() && (0.0..=1.0).contains(value)))
        .then_some(Self { cells })
    }
}

/// A finite row-major heat grid with explicit dimensions.
#[derive(Debug, Clone, PartialEq)]
pub struct HeatGrid {
    /// Number of rows represented by `cells`.
    pub rows: u16,
    /// Number of columns represented by `cells`.
    pub cols: u16,
    /// Heat values in row-major order.
    pub cells: Vec<f32>,
}

impl HeatGrid {
    /// Construct a heat grid after checking dimensions and values.
    #[must_use]
    pub fn new(rows: u16, cols: u16, cells: Vec<f32>) -> Option<Self> {
        let expected = checked_cell_count(rows, cols)?;
        (cells.len() == expected && cells.iter().all(|value| value.is_finite())).then_some(Self {
            rows,
            cols,
            cells,
        })
    }
}

fn checked_cell_count(rows: u16, cols: u16) -> Option<usize> {
    (rows != 0 && cols != 0).then_some(usize::from(rows).checked_mul(usize::from(cols))?)
}

/// Resample row-major cell averages using normalized rectangle overlap.
///
/// The operation preserves uniform fields and the mean intensity. Invalid
/// dimensions, lengths, or non-finite inputs return `None`.
/// The computation is `O(N_src * N_dst)`; at the 64×64 bound this is at most
/// roughly 16.8 million overlap checks for one resampling operation.
#[must_use]
#[allow(
    clippy::cast_precision_loss,
    reason = "grid dimensions are at most u16, so normalized coordinates are exact"
)]
#[allow(
    clippy::cast_possible_truncation,
    reason = "the output contract is f32 and narrowing the finite weighted average is intentional"
)]
pub fn resample_area(
    values: &[f32],
    src_rows: u16,
    src_cols: u16,
    dst_rows: u16,
    dst_cols: u16,
) -> Option<Vec<f32>> {
    let src_count = checked_cell_count(src_rows, src_cols)?;
    let dst_count = checked_cell_count(dst_rows, dst_cols)?;
    if values.len() != src_count || values.iter().any(|value| !value.is_finite()) {
        return None;
    }
    if src_rows == dst_rows && src_cols == dst_cols {
        return Some(values.to_vec());
    }

    let src_rows_f = f64::from(src_rows);
    let src_cols_f = f64::from(src_cols);
    let dst_rows_f = f64::from(dst_rows);
    let dst_cols_f = f64::from(dst_cols);
    let mut output = Vec::with_capacity(dst_count);
    for dst_row in 0..usize::from(dst_rows) {
        let dst_top = dst_row as f64 / dst_rows_f;
        let dst_bottom = (dst_row + 1) as f64 / dst_rows_f;
        for dst_col in 0..usize::from(dst_cols) {
            let dst_left = dst_col as f64 / dst_cols_f;
            let dst_right = (dst_col + 1) as f64 / dst_cols_f;
            let mut weighted = 0.0;
            for src_row in 0..usize::from(src_rows) {
                let src_top = src_row as f64 / src_rows_f;
                let src_bottom = (src_row + 1) as f64 / src_rows_f;
                let row_overlap = (dst_bottom.min(src_bottom) - dst_top.max(src_top)).max(0.0);
                if row_overlap == 0.0 {
                    continue;
                }
                for src_col in 0..usize::from(src_cols) {
                    let src_left = src_col as f64 / src_cols_f;
                    let src_right = (src_col + 1) as f64 / src_cols_f;
                    let col_overlap = (dst_right.min(src_right) - dst_left.max(src_left)).max(0.0);
                    weighted += f64::from(values[src_row * usize::from(src_cols) + src_col])
                        * row_overlap
                        * col_overlap;
                }
            }
            let area = (dst_bottom - dst_top) * (dst_right - dst_left);
            output.push((weighted / area) as f32);
        }
    }
    Some(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn srgb_transfer_matches_endpoints_and_knee() {
        for (encoded, expected, tolerance) in [
            (0.0, 0.0, f32::EPSILON),
            (0.04044, 0.003_130_031, 1e-9),
            (0.04045, 0.003_130_805, 1e-9),
            (0.04046, 0.003_131_595, 3e-9),
            (0.5, 0.214_041_14, f32::EPSILON),
            (1.0, 1.0, f32::EPSILON),
        ] {
            let linear = srgb_to_linear(encoded);
            assert!(
                (linear - expected).abs() < tolerance,
                "sRGB {encoded}: expected linear {expected}, got {linear}"
            );
        }
    }

    #[test]
    fn resample_area_identity_is_exact() {
        let values: Vec<f32> = (0_u16..144).map(|value| f32::from(value) / 10.0).collect();
        assert_eq!(resample_area(&values, 9, 16, 9, 16), Some(values));
    }

    #[test]
    fn resample_area_uniform_grid_stays_uniform_at_any_valid_size() {
        for (rows, cols) in [(4_u16, 4_u16), (9, 16), (64, 64)] {
            let values = vec![0.375; usize::from(rows) * usize::from(cols)];
            let result = resample_area(&values, rows, cols, 9, 16).unwrap();
            assert!(result.iter().all(|value| (*value - 0.375).abs() < 1e-6));
        }
    }

    #[test]
    fn resample_area_weights_partial_rows_and_columns() {
        for (src_rows, src_cols, dst_rows, dst_cols) in [(1, 3, 1, 2), (3, 1, 2, 1)] {
            let output = resample_area(&[0.0, 3.0, 6.0], src_rows, src_cols, dst_rows, dst_cols);
            assert_eq!(
                output.as_deref(),
                Some([1.0, 5.0].as_slice()),
                "{src_rows}x{src_cols} to {dst_rows}x{dst_cols} must resample with one unchanged axis"
            );
        }
        let output = resample_area(&[0.0, 3.0, 6.0, 9.0, 12.0, 15.0], 2, 3, 3, 2);
        assert_eq!(
            output.as_deref(),
            Some([1.0, 5.0, 5.5, 9.5, 10.0, 14.0].as_slice()),
            "a 2x3 to 3x2 resample must preserve asymmetric overlap weights"
        );
    }

    #[test]
    fn resample_area_rejects_zero_dimensions_and_malformed_values() {
        assert_eq!(
            resample_area(&[], 0, 1, 1, 1),
            None,
            "a source with zero rows cannot supply any luma"
        );
        assert_eq!(
            resample_area(&[0.0], 1, 1, 1, 0),
            None,
            "a destination with zero columns cannot hold any luma"
        );
        assert_eq!(
            resample_area(&[0.0, 1.0], 1, 1, 1, 1),
            None,
            "a surplus source cell must be rejected even for identity resampling"
        );
        assert_eq!(
            resample_area(&[f32::INFINITY], 1, 1, 1, 1),
            None,
            "non-finite source luma must be rejected even for identity resampling"
        );
    }

    #[test]
    fn luma_grid_rejects_non_finite_and_out_of_range_values() {
        let valid = vec![0.5; usize::from(LUMA_GRID_ROWS) * usize::from(LUMA_GRID_COLS)];
        assert!(LumaGrid::new(valid.clone()).is_some());

        let mut too_high = valid.clone();
        too_high[0] = 1.1;
        assert!(LumaGrid::new(too_high).is_none());

        let mut negative = valid.clone();
        negative[0] = -0.1;
        assert!(LumaGrid::new(negative).is_none());

        let mut nan = valid;
        nan[0] = f32::NAN;
        assert!(LumaGrid::new(nan).is_none());
    }

    #[test]
    fn reduce_rgba8_maps_black_white_and_primary_colors() {
        let cases = [
            ([0, 0, 0, 255], 0.0),
            ([255, 255, 255, 255], 1.0),
            ([255, 0, 0, 255], 0.2126),
            ([0, 255, 0, 255], 0.7152),
            ([0, 0, 255, 255], 0.0722),
        ];
        for (pixel, expected) in cases {
            let rgba = pixel.repeat(16 * 9);
            let grid = reduce_rgba8_to_luma_grid(&rgba, 16, 9, 16 * 4, 9, 16).unwrap();
            assert!(
                grid.cells
                    .iter()
                    .all(|value| (*value - expected).abs() < 1e-6)
            );
        }
    }

    #[test]
    fn reduce_rgba8_matches_srgb_branch_boundary() {
        for (pixel, expected) in [
            ([10_u8, 10, 10, 255], 0.003_035_27),
            ([11_u8, 11, 11, 255], 0.003_346_536),
        ] {
            let rgba = pixel.repeat(16 * 9);
            let grid = reduce_rgba8_to_luma_grid(&rgba, 16, 9, 64, 9, 16).unwrap();
            assert!(
                (grid.cells[0] - expected).abs() < 1e-8,
                "RGBA8 gray {} must have linear luma {expected}, got {}",
                pixel[0],
                grid.cells[0]
            );
        }
    }

    #[test]
    fn reduce_rgba8_ignores_padded_stride_bytes() {
        let mut rgba = vec![0_u8; 68 * 9];
        for row in 0..9 {
            for col in 0..16 {
                let offset = row * 68 + col * 4;
                rgba[offset..offset + 4].copy_from_slice(&[255, 255, 255, 255]);
            }
            rgba[row * 68 + 64..row * 68 + 68].fill(0);
        }
        let grid = reduce_rgba8_to_luma_grid(&rgba, 16, 9, 68, 9, 16).unwrap();
        assert!(grid.cells.iter().all(|value| (*value - 1.0).abs() < 1e-6));
    }

    #[test]
    fn reduce_rgba8_covers_non_divisible_source_dimensions() {
        let mut rgba = [0, 0, 0, 255].repeat(35 * 20);
        for (x, y, pixel) in [
            (2, 2, [255, 255, 255, 255]),
            (3, 2, [255, 0, 0, 255]),
            (2, 3, [0, 255, 0, 255]),
            (3, 3, [0, 0, 255, 255]),
            (34, 19, [255, 255, 255, 255]),
        ] {
            let offset = (y * 35 + x) * 4;
            rgba[offset..offset + 4].copy_from_slice(&pixel);
        }
        let grid = reduce_rgba8_to_luma_grid(&rgba, 35, 20, 140, 9, 16).unwrap();
        let mut expected = [0.0; 144];
        expected[0] = 1.0 / 9.0;
        expected[1] = 0.2126 / 6.0;
        expected[16] = 0.7152 / 6.0;
        expected[17] = 0.0722 / 4.0;
        expected[143] = 0.25;
        assert_eq!(grid.cells.len(), expected.len());
        for (cell, (actual, expected)) in grid.cells.iter().zip(expected).enumerate() {
            assert!(
                (actual - expected).abs() < 1e-7,
                "35x20 pixel placement: cell {cell} expected {expected}, got {actual}"
            );
        }
    }

    #[test]
    fn reduce_rgba8_averages_linear_luma_not_gamma_channels() {
        let mut rgba = vec![0_u8; 32 * 18 * 4];
        for channel in rgba.as_chunks_mut::<4>().0 {
            channel[3] = 255;
        }
        rgba[3] = 255;
        rgba[0..3].fill(255);
        let grid = reduce_rgba8_to_luma_grid(&rgba, 32, 18, 128, 9, 16).unwrap();
        assert!((grid.cells[0] - 0.25).abs() < 1e-6);
    }

    #[test]
    fn reduce_rgba8_composites_alpha_over_black_in_linear_light() {
        let pixel = [255, 0, 0, 128];
        let rgba = pixel.repeat(16 * 9);
        let grid = reduce_rgba8_to_luma_grid(&rgba, 16, 9, 64, 9, 16).unwrap();
        let alpha = 128.0 / 255.0;
        let expected = 0.2126 * alpha;
        assert!((grid.cells[0] - expected).abs() < 1e-6);
    }

    #[test]
    fn reduce_rgba8_rejects_malformed_length_and_stride() {
        let rgba = vec![0_u8; 16 * 9 * 4];
        assert!(reduce_rgba8_to_luma_grid(&rgba[..rgba.len() - 1], 16, 9, 64, 9, 16).is_err());
        assert!(reduce_rgba8_to_luma_grid(&rgba, 16, 9, 63, 9, 16).is_err());
        assert!(reduce_rgba8_to_luma_grid(&rgba, 16, 9, 64, 0, 16).is_err());
    }

    #[test]
    fn reduce_rgba8_reports_which_dimension_is_invalid() {
        for (width, height, rows, cols) in
            [(0, 9, 9, 16), (16, 0, 9, 16), (16, 9, 0, 16), (16, 9, 9, 0)]
        {
            assert_eq!(
                reduce_rgba8_to_luma_grid(&[], width, height, 64, rows, cols),
                Err(GridError::InvalidDimensions),
                "zero dimension in {width}x{height} input, {rows}x{cols} grid"
            );
        }
        for (rows, cols) in [(8, 16), (9, 15)] {
            assert_eq!(
                reduce_rgba8_to_luma_grid(&[], 16, 9, 64, rows, cols),
                Err(GridError::InvalidOutputDimensions { rows, cols }),
                "unsupported output dimensions {rows}x{cols}"
            );
        }
    }

    #[test]
    fn reduce_rgba8_produces_deterministic_16_by_9_output() {
        let mut rgba = vec![0_u8; 16 * 9 * 4];
        for row in 0..9 {
            for col in 0..16 {
                let offset = (row * 16 + col) * 4;
                rgba[offset..offset + 4].copy_from_slice(&[
                    u8::try_from(col * 16).unwrap(),
                    u8::try_from(row * 16).unwrap(),
                    0,
                    255,
                ]);
            }
        }
        let grid = reduce_rgba8_to_luma_grid(&rgba, 16, 9, 64, 9, 16).unwrap();
        assert_eq!(grid.cells.len(), 144);
        assert_eq!(
            grid.cells,
            reduce_rgba8_to_luma_grid(&rgba, 16, 9, 64, 9, 16)
                .unwrap()
                .cells
        );
        assert!(grid.cells[0] < grid.cells[143]);
    }

    proptest! {
        #[test]
        fn resample_area_outputs_finite_values_inside_input_range(
            (src_rows, src_cols, values, dst_rows, dst_cols) in
                (1u16..=64, 1u16..=64).prop_flat_map(|(rows, cols)| {
                    let len = usize::from(rows) * usize::from(cols);
                    (Just(rows), Just(cols), prop::collection::vec(-1000.0f32..1000.0, len..=len), 1u16..=64, 1u16..=64)
                }),
        ) {
            let output = resample_area(&values, src_rows, src_cols, dst_rows, dst_cols).unwrap();
            let min = values.iter().copied().fold(f32::INFINITY, f32::min);
            let max = values.iter().copied().fold(f32::NEG_INFINITY, f32::max);
            prop_assert!(output.iter().all(|value| value.is_finite() && *value >= min - 1e-4 && *value <= max + 1e-4));
        }

        #[test]
        fn resample_area_conserves_mean_intensity(
            (src_rows, src_cols, values, dst_rows, dst_cols) in
                (1u16..=64, 1u16..=64).prop_flat_map(|(rows, cols)| {
                    let len = usize::from(rows) * usize::from(cols);
                    (Just(rows), Just(cols), prop::collection::vec(0.0f32..1.0, len..=len), 1u16..=64, 1u16..=64)
                }),
        ) {
            let output = resample_area(&values, src_rows, src_cols, dst_rows, dst_cols).unwrap();
            let source_count = u32::try_from(values.len()).unwrap_or(u32::MAX);
            let output_count = u32::try_from(output.len()).unwrap_or(u32::MAX);
            let source_mean = values.iter().map(|v| f64::from(*v)).sum::<f64>() / f64::from(source_count);
            let output_mean = output.iter().map(|v| f64::from(*v)).sum::<f64>() / f64::from(output_count);
            prop_assert!((source_mean - output_mean).abs() < 1e-4);
        }
    }
}
