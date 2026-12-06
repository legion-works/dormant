//! Sparse linear-luminance scanning and cached screensaver image grids.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::SystemTime;

use dormant_core::spatial_grid::{
    LUMA_GRID_COLS, LUMA_GRID_ROWS, LumaGrid, linear_luma as core_linear_luma,
    srgb_to_linear as core_srgb_to_linear,
};
use dormant_core::types::DisplayId;
use image::{GenericImageView, ImageReader};
use thiserror::Error;

use crate::prescale::{ScreenCopies, SourceStamp};

/// A source-level luminance class for video items.
#[allow(missing_docs)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WearTag {
    Dark,
    Medium,
    Bright,
}

/// Shared process-memory catalog of scanned luma grids.
pub type LumaCatalog = Arc<RwLock<HashMap<String, LumaGrid>>>;

/// One generation-owned image scan request.
#[derive(Clone)]
pub struct LumaScanJob {
    /// Display whose playlist contains the item.
    pub display_id: DisplayId,
    /// Playlist URI used as the catalog key and warning anchor.
    pub uri: String,
    /// Local image path to decode.
    pub path: PathBuf,
    /// Process-owned cache retained across reloads.
    pub cache: Arc<LumaCache>,
    /// Process-owned catalog updated after a successful scan.
    pub catalog: LumaCatalog,
    /// Optional screen-size cache for the output using this image.
    pub screen_copies: Option<ScreenCopies>,
}

/// Convert one normalized sRGB channel to linear light.
#[must_use]
pub fn srgb_to_linear(channel: f32) -> f32 {
    core_srgb_to_linear(channel)
}

/// Calculate Rec. 709 luminance after transfer-function conversion.
#[must_use]
pub fn linear_luma(rgb: [f32; 3]) -> f32 {
    core_linear_luma(rgb)
}

/// Return the ratified flat linear-light grid for a video wear tag.
///
/// # Panics
///
/// Panics only if the fixed grid contract changes incompatibly.
#[must_use]
pub fn flat_grid_for_tag(tag: WearTag) -> LumaGrid {
    let value = match tag {
        WearTag::Dark => 0.15,
        WearTag::Medium => 0.45,
        WearTag::Bright => 0.75,
    };
    LumaGrid::new(vec![
        value;
        usize::from(LUMA_GRID_ROWS)
            * usize::from(LUMA_GRID_COLS)
    ])
    .expect("valid flat grid")
}

/// Image scanner with a path-and-modification-time cache.
#[derive(Default)]
pub struct LumaCache {
    /// Playlist scans contribute at most the configured playlist item cap;
    /// replacing entries on mtime changes keeps stale versions from growing.
    entries: RwLock<HashMap<PathBuf, (SystemTime, LumaGrid)>>,
}

impl LumaCache {
    /// Create an empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: RwLock::new(HashMap::new()),
        }
    }

    /// Decode and sparsely sample an image, reusing a matching metadata entry.
    ///
    /// # Errors
    ///
    /// Returns an error when metadata, format detection, or decoding fails.
    ///
    /// # Panics
    ///
    /// Panics only if another thread poisoned the cache lock.
    pub fn scan_path(&self, path: &Path) -> Result<LumaGrid, LumaScanError> {
        self.scan_path_with_copies(path, None)
    }

    /// Scan source luminance and, when enabled, prepare a copy for playback.
    ///
    /// # Errors
    /// Returns an error if the source cannot be read or sampled. Cache errors
    /// do not prevent luminance sampling.
    ///
    /// # Panics
    /// Panics only if another thread poisoned the cache lock.
    #[allow(clippy::too_many_lines)]
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "sample coordinates are bounded by decoded image dimensions"
    )]
    pub fn scan_path_with_copies(
        &self,
        path: &Path,
        copies: Option<&ScreenCopies>,
    ) -> Result<LumaGrid, LumaScanError> {
        let canonical = path.canonicalize().map_err(LumaScanError::Canonicalize)?;
        let modified = std::fs::metadata(&canonical)
            .map_err(LumaScanError::Metadata)?
            .modified()
            .map_err(LumaScanError::Modified)?;
        let copy_request = copies.and_then(|copies| {
            SourceStamp::read(&canonical)
                .ok()
                .map(|stamp| (copies, stamp))
        });
        let cached = self
            .entries
            .read()
            .expect("luma cache lock")
            .get(&canonical)
            .filter(|(mtime, _)| *mtime == modified)
            .map(|(_, grid)| grid.clone());
        if let Some(grid) = cached {
            if let Some((copies, stamp)) = &copy_request
                && let Err(error) = copies.prepare_cached_source(&canonical, stamp)
            {
                tracing::debug!(event = "screensaver_prescale_failed", path = %canonical.display(), %error);
            }
            return Ok(grid);
        }
        let decoded = ImageReader::open(&canonical)
            .map_err(LumaScanError::Open)?
            .with_guessed_format()
            .map_err(LumaScanError::Format)?
            .decode()
            .map_err(LumaScanError::Decode)?;
        let width = decoded.width();
        let height = decoded.height();
        // Convert only the sampled pixels. A full RGBA copy of a large image
        // adds four bytes per pixel to the peak memory of the scan.
        let mut cells = Vec::with_capacity(144);
        for row in 0..usize::from(LUMA_GRID_ROWS) {
            for col in 0..usize::from(LUMA_GRID_COLS) {
                let mut sum = 0.0;
                for sample_row in 0..4 {
                    for sample_col in 0..4 {
                        let x = ((((col as f32 + (sample_col as f32 + 0.5) / 4.0) / 16.0)
                            * width as f32)
                            .floor())
                        .min(width.saturating_sub(1) as f32) as u32;
                        let y = ((((row as f32 + (sample_row as f32 + 0.5) / 4.0) / 9.0)
                            * height as f32)
                            .floor())
                        .min(height.saturating_sub(1) as f32)
                            as u32;
                        let pixel = decoded.get_pixel(x, y).0;
                        let alpha = f32::from(pixel[3]) / 255.0;
                        // Composite over black in linear light: convert the
                        // encoded channels before applying coverage alpha.
                        sum += linear_luma([
                            f32::from(pixel[0]) / 255.0,
                            f32::from(pixel[1]) / 255.0,
                            f32::from(pixel[2]) / 255.0,
                        ]) * alpha;
                    }
                }
                cells.push(sum / 16.0);
            }
        }
        let grid = LumaGrid::new(cells).ok_or(LumaScanError::InvalidGrid)?;
        if let Some((copies, stamp)) = &copy_request
            && let Err(error) = copies.prepare_version(&canonical, stamp, &decoded)
        {
            tracing::debug!(event = "screensaver_prescale_failed", path = %canonical.display(), %error);
        }
        let mut entries = self.entries.write().expect("luma cache lock");
        entries.retain(|cached_path, _| cached_path != &canonical);
        entries.insert(canonical, (modified, grid.clone()));
        Ok(grid)
    }
}

#[derive(Debug, Error)]
/// Errors encountered while reading or sampling an image.
pub enum LumaScanError {
    /// Canonical path resolution failed.
    #[error("failed to canonicalize image path: {0}")]
    Canonicalize(std::io::Error),
    /// Metadata lookup failed.
    #[error("failed to read image metadata: {0}")]
    Metadata(std::io::Error),
    /// Modification time lookup failed.
    #[error("failed to read image modification time: {0}")]
    Modified(std::io::Error),
    /// Image file opening failed.
    #[error("failed to open image: {0}")]
    Open(std::io::Error),
    /// Image format detection failed.
    #[error("failed to determine image format: {0}")]
    Format(std::io::Error),
    /// Image decoding failed.
    #[error("failed to decode image: {0}")]
    Decode(image::ImageError),
    /// The sampled result violated the fixed grid contract.
    #[error("decoded image produced an invalid luma grid")]
    InvalidGrid,
}

#[cfg(test)]
mod tests {
    use super::{LumaCache, WearTag, flat_grid_for_tag, linear_luma, srgb_to_linear};
    use dormant_core::spatial_grid::{LUMA_GRID_COLS, LUMA_GRID_ROWS, reduce_rgba8_to_luma_grid};
    use image::{ImageBuffer, Rgba};
    use std::fs;
    use std::time::{Duration, UNIX_EPOCH};
    use tempfile::tempdir;

    #[test]
    fn srgb_transfer_uses_linear_segment_at_threshold() {
        assert!((srgb_to_linear(0.04045) - 0.003_130_805).abs() < 1e-7);
        assert!((srgb_to_linear(0.04046) - 0.003_131_595).abs() < 1e-7);
    }
    #[test]
    fn primary_color_luma_uses_rec709_coefficients_after_linearization() {
        assert!((linear_luma([1.0, 0.0, 0.0]) - 0.2126).abs() < 1e-7);
        assert!((linear_luma([0.0, 1.0, 0.0]) - 0.7152).abs() < 1e-7);
        assert!((linear_luma([0.0, 0.0, 1.0]) - 0.0722).abs() < 1e-7);
    }
    #[test]
    fn scanner_returns_16_by_9_row_major_grid() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("fixture.png");
        ImageBuffer::from_fn(32, 18, |_, _| Rgba([128_u8, 128, 128, 128]))
            .save(&path)
            .unwrap();
        let grid = LumaCache::new().scan_path(&path).unwrap();
        assert_eq!(
            grid.cells.len(),
            usize::from(LUMA_GRID_ROWS * LUMA_GRID_COLS)
        );
        // Alpha is coverage over black, applied to the LINEAR luminance —
        // it is not premultiplied into the encoded channels (issue #283).
        let alpha = 128.0 / 255.0;
        let expected = linear_luma([128.0 / 255.0; 3]) * alpha;
        assert!(grid.cells.iter().all(|v| (*v - expected).abs() < 1e-5));
    }

    #[test]
    fn scanner_composites_translucent_white_over_black_in_linear_light() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("translucent-white.png");
        ImageBuffer::from_fn(16, 9, |_, _| Rgba([255_u8, 255, 255, 128]))
            .save(&path)
            .unwrap();

        let grid = LumaCache::new().scan_path(&path).unwrap();
        assert!(grid.cells.iter().all(|value| (*value - 0.5).abs() < 0.005));
    }
    #[test]
    fn scanner_stratified_samples_preserve_black_and_white_halves() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("halves.png");
        ImageBuffer::from_fn(64, 36, |x, _| {
            if x < 32 {
                Rgba([0_u8, 0, 0, 255])
            } else {
                Rgba([255_u8, 255, 255, 255])
            }
        })
        .save(&path)
        .unwrap();
        let grid = LumaCache::new().scan_path(&path).unwrap();
        for row in 0..9 {
            for col in 0..16 {
                let value = grid.cells[row * 16 + col];
                if col < 8 {
                    assert!(value < 0.001);
                } else {
                    assert!((value - 1.0).abs() < 1e-6);
                }
            }
        }
    }

    #[test]
    fn scanner_and_frame_reduction_agree_on_linear_alpha_and_cell_edges() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("colored-edges.png");
        let rgba = ImageBuffer::from_fn(64, 36, |x, y| {
            Rgba(match (x, y) {
                (3, 3) => [64_u8, 128, 192, 128],
                (4, 3) => [64, 128, 192, 255],
                (3, 4) => [64, 128, 192, 0],
                (63, 35) => [0, 255, 0, 255],
                _ => [0, 0, 0, 255],
            })
        });
        rgba.save(&path).unwrap();
        let scanned = LumaCache::new().scan_path(&path).unwrap();
        let reduced = reduce_rgba8_to_luma_grid(rgba.as_raw(), 64, 36, 256, 9, 16).unwrap();

        let mut expected = [0.0; 144];
        expected[0] = 0.102_069_22 / 16.0;
        expected[1] = 0.203_341_02 / 16.0;
        expected[143] = 0.7152 / 16.0;
        for (cell, expected) in expected.into_iter().enumerate() {
            let scanned = scanned.cells[cell];
            let reduced = reduced.cells[cell];
            assert!(
                (scanned - expected).abs() < 1e-7,
                "screensaver cell {cell}: expected linear-alpha mean {expected}, got {scanned}"
            );
            assert!(
                (reduced - scanned).abs() < 1e-7,
                "active frame cell {cell}: expected screensaver mean {scanned}, got {reduced}"
            );
        }
    }

    #[test]
    fn scanner_handles_images_smaller_than_the_luma_grid() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("tiny.png");
        ImageBuffer::from_fn(8, 5, |_, _| Rgba([64_u8, 64, 64, 255]))
            .save(&path)
            .unwrap();
        let grid = LumaCache::new().scan_path(&path).unwrap();
        assert_eq!(grid.cells.len(), 144);
        assert!(grid.cells.iter().all(|value| value.is_finite()));
    }
    #[test]
    fn cache_key_changes_when_mtime_changes() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("cache.png");
        ImageBuffer::from_pixel(16, 9, Rgba([10_u8, 10, 10, 255]))
            .save(&path)
            .unwrap();
        let cache = LumaCache::new();
        let first = cache.scan_path(&path).unwrap();
        let before = fs::metadata(&path).unwrap().modified().unwrap();
        ImageBuffer::from_pixel(16, 9, Rgba([240_u8, 240, 240, 255]))
            .save(&path)
            .unwrap();

        // Stamp the mtime forward explicitly instead of assuming the second
        // write lands in a later clock tick. Windows file times advance on the
        // ~15.6 ms system tick, so two writes this close share one mtime and
        // the precondition below fails through no fault of the cache. Linux
        // nanosecond timestamps hide that, which is why this only surfaced
        // once the Windows leg ran each test in its own (faster) process.
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(before + Duration::from_secs(2))
            .unwrap();

        let after = fs::metadata(&path).unwrap().modified().unwrap();
        assert_ne!(before, after, "precondition: the mtime must have moved");
        let second = cache.scan_path(&path).unwrap();
        assert_ne!(first, second);
    }

    #[test]
    fn cache_reuses_same_mtime_through_canonical_path_only() {
        let dir = tempdir().unwrap();
        let first = dir.path().join("first.png");
        let second = dir.path().join("second.png");
        let subdir = dir.path().join("subdir");
        fs::create_dir(&subdir).unwrap();
        let alias = subdir.join("..").join("first.png");
        let mtime = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        for (path, rgba) in [(&first, [0_u8, 0, 0, 255]), (&second, [255, 255, 255, 255])] {
            ImageBuffer::from_pixel(16, 9, Rgba(rgba))
                .save(path)
                .unwrap();
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(mtime)
                .unwrap();
        }
        assert_eq!(
            fs::metadata(&first).unwrap().modified().unwrap(),
            fs::metadata(&second).unwrap().modified().unwrap(),
            "fixture paths must have the same mtime"
        );

        let cache = LumaCache::new();
        let dark = cache.scan_path(&first).unwrap();
        let bright = cache.scan_path(&second).unwrap();
        assert_ne!(
            dark, bright,
            "different image paths with the same mtime must not share a cache entry"
        );

        fs::write(&first, b"not a PNG").unwrap();
        fs::File::options()
            .write(true)
            .open(&first)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        let cached = cache
            .scan_path(&alias)
            .expect("a matching canonical path and mtime must bypass decoding");
        assert_eq!(
            cached, dark,
            "the alias must return the original cached grid"
        );
    }

    #[test]
    fn scanner_returns_error_when_file_vanishes_between_scans() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("vanished.png");
        ImageBuffer::from_pixel(8, 5, Rgba([64_u8, 64, 64, 255]))
            .save(&path)
            .unwrap();
        let cache = LumaCache::new();
        cache.scan_path(&path).unwrap();
        fs::remove_file(&path).unwrap();
        assert!(cache.scan_path(&path).is_err());
    }
    #[test]
    fn video_wear_tags_map_to_flat_linear_grids() {
        for (tag, expected) in [
            (WearTag::Dark, 0.15),
            (WearTag::Medium, 0.45),
            (WearTag::Bright, 0.75),
        ] {
            let grid = flat_grid_for_tag(tag);
            assert!(
                grid.cells
                    .iter()
                    .all(|v| (*v - expected).abs() < f32::EPSILON)
            );
        }
    }
}
