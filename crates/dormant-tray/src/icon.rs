//! Pure pixel operations on the baked base mark pixmap.
//!
//! The build script (`build.rs`) rasterizes `design/web-ui/assets/mark.svg`
//! once per tray size (22/24/32/48) into ARGB32 big-endian blobs and
//! embeds them via `include_bytes!`.  This module takes those base blobs
//! and derives the variant pixmaps:
//!
//! - **paused** — base + a small yellow `||` badge in the bottom-right
//!   corner (notification-dot idiom).
//! - **failure** — base + a small red `!` badge in the same bottom-right
//!   corner geometry as the pause badge (distinct colour + glyph so the
//!   two overlay states are never confused at a glance).
//! - **unreachable** — base desaturated (each RGB mixed 50% toward mid
//!   grey).
//!
//! Normal and Attention share the base blob: the mark IS the dormant
//! green, so "Attention" reads as "this is the brand — the engine is
//! currently working on something".  The variant only matters when the
//! operator took an action (paused) or the daemon died (unreachable).
//!
//! No `ksni` types live here so the pixel ops are testable on every
//! platform (Windows / macOS CI legs).

/// Tray sizes pre-baked by `build.rs`.  Must match the `SIZES` constant
/// there; changing one without the other is a compile error from the
/// `include_bytes!` expansion.
pub const SIZES: &[u32] = &[22, 24, 32, 48];

// Compile-time-embedded base-mark pixmaps.  `env!("OUT_DIR")` is
// resolved by the compiler at build time (it freezes the OUT_DIR that
// `build.rs` wrote to), and `include_bytes!` bakes the bytes into the
// compiled binary.  The installed `dormant-tray` therefore carries the
// icons with it — there is no runtime read of `OUT_DIR` or the build
// tree.  See `load_does_not_depend_on_out_dir_at_runtime` for the
// regression test that guards this invariant.
//
// These constants exist once per supported size; adding a new size
// requires a matching constant here and an entry in `build.rs`'s
// `SIZES`.  The compiler will fail with a clear "file not found" if
// either side drifts.
const BLOB_22: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/mark_22.bin"));
const BLOB_24: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/mark_24.bin"));
const BLOB_32: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/mark_32.bin"));
const BLOB_48: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/mark_48.bin"));

// Compile-time-embedded per-item menu glyphs (16×16 PNG, RGBA8).  The
// same `include_bytes!(concat!(env!("OUT_DIR"), …))` pattern as the
// mark blobs above — see `load_does_not_depend_on_out_dir_at_runtime`
// for the runtime-environment-independence contract.
//
// Each glyph SVG lives at `crates/dormant-tray/assets/glyphs/<name>.svg`
// and is rasterized to PNG by `build.rs`.  Adding a new glyph requires
// (1) the SVG file, (2) a `GLYPHS` entry in `build.rs`, and (3) a
// `const` here — the compiler will reject the build if any step drifts.
const GLYPH_PAUSE_PNG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/glyph_pause.png"));
const GLYPH_PLAY_PNG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/glyph_play.png"));
const GLYPH_DISPLAY_OFF_PNG: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/glyph_display-off.png"));
const GLYPH_DISPLAY_ON_PNG: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/glyph_display-on.png"));
const GLYPH_WEB_PNG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/glyph_web.png"));
const GLYPH_EXIT_PNG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/glyph_exit.png"));
const GLYPH_INFO_PNG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/glyph_info.png"));

/// The per-item menu glyph set.
///
/// Embedded as PNG bytes at build time; the `ksni::StandardItem.icon_data`
/// field carries the byte slice directly.  The list is closed (not
/// user-extensible at runtime) so every menu entry's glyph is known
/// to the compiler — no missing-icon fallback paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Glyph {
    /// Pause glyph (two vertical bars).
    Pause,
    /// Play / resume glyph (right-pointing triangle).
    Play,
    /// Display-off glyph (monitor outline with diagonal slash).
    DisplayOff,
    /// Display-on glyph (monitor outline with stand).
    DisplayOn,
    /// Web / globe glyph.
    Web,
    /// Exit / quit glyph (door + arrow).
    Exit,
    /// Info glyph (i in a circle) — used for the disabled "Paused —
    /// Resume to restore" status line.
    Info,
}

impl Glyph {
    /// The PNG bytes for this glyph, suitable for `ksni::StandardItem.icon_data`.
    #[must_use]
    pub fn png_bytes(self) -> &'static [u8] {
        match self {
            Glyph::Pause => GLYPH_PAUSE_PNG,
            Glyph::Play => GLYPH_PLAY_PNG,
            Glyph::DisplayOff => GLYPH_DISPLAY_OFF_PNG,
            Glyph::DisplayOn => GLYPH_DISPLAY_ON_PNG,
            Glyph::Web => GLYPH_WEB_PNG,
            Glyph::Exit => GLYPH_EXIT_PNG,
            Glyph::Info => GLYPH_INFO_PNG,
        }
    }
}

/// All ARGB32 blobs at every size, in their three derived variants.
///
/// Holds owned `Vec<u8>` for each (state, size) pair.  The tray binary
/// builds one of these at startup and reuses it on every status refresh
/// — the pixels never change between daemon events, only the *choice* of
/// which pixmap to expose to `ksni` changes.
#[derive(Debug, Clone)]
pub struct IconSet {
    /// Size → ARGB32 BE bytes (the unmodified base mark).
    pub base: Vec<(u32, Vec<u8>)>,
    /// Size → ARGB32 BE bytes (base + pause-badge overlay).
    pub paused: Vec<(u32, Vec<u8>)>,
    /// Size → ARGB32 BE bytes (base + failure-badge overlay).
    pub failure: Vec<(u32, Vec<u8>)>,
    /// Size → ARGB32 BE bytes (base desaturated toward grey).
    pub unreachable: Vec<(u32, Vec<u8>)>,
}

impl IconSet {
    /// Build the icon set from the compile-time-embedded base blobs
    /// and derive the paused / unreachable variants in pure Rust.
    ///
    /// The base blobs are baked into the binary by `include_bytes!`
    /// (see the module-level constants); `load` performs zero
    /// filesystem I/O and reads zero environment variables, so the
    /// installed `dormant-tray` carries its icons with it.
    #[must_use]
    pub fn load() -> Self {
        let raw: [(u32, &[u8]); SIZES.len()] =
            [(22, BLOB_22), (24, BLOB_24), (32, BLOB_32), (48, BLOB_48)];

        let mut base = Vec::with_capacity(SIZES.len());
        let mut paused = Vec::with_capacity(SIZES.len());
        let mut failure = Vec::with_capacity(SIZES.len());
        let mut unreachable = Vec::with_capacity(SIZES.len());

        for (size, bytes) in raw {
            let mut p = bytes.to_vec();
            draw_pause_badge(&mut p, size);
            let mut f = bytes.to_vec();
            draw_failure_badge(&mut f, size);
            let mut u = bytes.to_vec();
            desaturate(&mut u);

            base.push((size, bytes.to_vec()));
            paused.push((size, p));
            failure.push((size, f));
            unreachable.push((size, u));
        }

        Self {
            base,
            paused,
            failure,
            unreachable,
        }
    }
}

/// Draw a yellow `||` badge in the bottom-right corner of an ARGB32 BE
/// pixmap.
///
/// The badge occupies roughly the inner 40% of the bottom-right quadrant
/// and contains two thin vertical bars on a yellow rounded background.
/// Pure pixel write — no anti-aliasing, no translucency beyond the
/// straight-alpha over-composite below.
///
/// Public for unit testing.
// `bar_y0`/`bar_y1` etc. read more naturally than e.g. `bar_y_start`;
// silence the similar-names lint deliberately for this geometry block.
#[allow(clippy::similar_names)]
pub fn draw_pause_badge(pixels: &mut [u8], size: u32) {
    let s = size.cast_signed();
    // Badge anchor: bottom-right corner, 40% of side length.
    let badge_w = (s * 2) / 5;
    let badge_h = (s * 2) / 5;
    let badge_x0 = s - badge_w - (s / 12).max(1);
    let badge_y0 = s - badge_h - (s / 12).max(1);
    let badge_x1 = badge_x0 + badge_w;
    let badge_y1 = badge_y0 + badge_h;

    // Yellow opaque fill #F5C518 (RGB), straight alpha 255.
    // ARGB BE bytes: [A=255, R=245, G=197, B=24].
    let fill: [u8; 4] = [0xFF, 0xF5, 0xC5, 0x18];

    // Two vertical bars — dark on yellow.
    // ARGB BE bytes: [A=255, R=33, G=33, B=33].
    let bar: [u8; 4] = [0xFF, 0x21, 0x21, 0x21];

    // `badge_w` is small (≤ 19 for our largest size 48), so the i32
    // intermediate from f32 is in-range and the truncation is exact.
    #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
    let stroke_px = (f64::from(badge_w) * 0.12).ceil().max(1.0) as i32;

    // Fill the badge background (excluding a 1-px transparent inset so
    // the badge reads as a distinct shape against the green mark).
    for y in badge_y0..badge_y1 {
        for x in badge_x0..badge_x1 {
            // Skip a 1-px transparent inset — keeps the badge slightly
            // off the corner for legibility.
            if x == badge_x0 || y == badge_y0 || x == badge_x1 - 1 || y == badge_y1 - 1 {
                continue;
            }
            blend_pixel(pixels, size, x, y, fill);
        }
    }

    // Two vertical bars at the horizontal center of the badge.
    let inner_w = badge_x1 - badge_x0 - 2;
    let gap = (inner_w / 5).max(1);
    let bar_w = ((inner_w - gap * 3) / 2).max(1);
    let bar_x0 = badge_x0 + 1 + gap;
    let bar_x1 = bar_x0 + bar_w;
    let bar_x2 = bar_x1 + gap;
    let bar_x3 = bar_x2 + bar_w;
    let bar_y0 = badge_y0 + stroke_px.max(2);
    let bar_y1 = badge_y1 - stroke_px.max(2) - 1;

    for y in bar_y0..bar_y1 {
        for x in bar_x0..bar_x1 {
            blend_pixel(pixels, size, x, y, bar);
        }
        for x in bar_x2..bar_x3 {
            blend_pixel(pixels, size, x, y, bar);
        }
    }
}

/// Draw a red `!` badge in the bottom-right corner of an ARGB32 BE
/// pixmap.
///
/// Reuses [`draw_pause_badge`]'s badge geometry (same anchor, same size)
/// so the paused and failure overlays never fight for screen space; only
/// the fill colour (red instead of yellow) and the glyph (an
/// exclamation mark — a stem bar plus a dot — instead of two bars)
/// differ, so the two states stay visually distinct at tray resolution.
///
/// Public for unit testing.
#[allow(clippy::similar_names)]
pub fn draw_failure_badge(pixels: &mut [u8], size: u32) {
    let s = size.cast_signed();
    // Same badge anchor/size as `draw_pause_badge` — bottom-right corner,
    // 40% of side length.
    let badge_w = (s * 2) / 5;
    let badge_h = (s * 2) / 5;
    let badge_x0 = s - badge_w - (s / 12).max(1);
    let badge_y0 = s - badge_h - (s / 12).max(1);
    let badge_x1 = badge_x0 + badge_w;
    let badge_y1 = badge_y0 + badge_h;

    // Red opaque fill #E53935 (RGB), straight alpha 255.
    // ARGB BE bytes: [A=255, R=229, G=57, B=53].
    let fill: [u8; 4] = [0xFF, 0xE5, 0x39, 0x35];

    // Exclamation glyph — white on red.
    // ARGB BE bytes: [A=255, R=255, G=255, B=255].
    let glyph: [u8; 4] = [0xFF, 0xFF, 0xFF, 0xFF];

    // `badge_w` is small (≤ 19 for our largest size 48), so the i32
    // intermediate from f32 is in-range and the truncation is exact.
    #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
    let stroke_px = (f64::from(badge_w) * 0.12).ceil().max(1.0) as i32;

    // Fill the badge background (excluding a 1-px transparent inset so
    // the badge reads as a distinct shape against the green mark).
    for y in badge_y0..badge_y1 {
        for x in badge_x0..badge_x1 {
            if x == badge_x0 || y == badge_y0 || x == badge_x1 - 1 || y == badge_y1 - 1 {
                continue;
            }
            blend_pixel(pixels, size, x, y, fill);
        }
    }

    // Exclamation mark: a vertical stem occupying the top ~55% of the
    // badge's inner height, centered horizontally, followed by a small
    // square dot at the bottom — the same vertical extent the pause
    // badge's bars use.
    let inner_w = badge_x1 - badge_x0 - 2;
    let stem_w = (inner_w / 4).max(1);
    let stem_x0 = badge_x0 + 1 + (inner_w - stem_w) / 2;
    let stem_x1 = stem_x0 + stem_w;

    let bar_y0 = badge_y0 + stroke_px.max(2);
    let bar_y1 = badge_y1 - stroke_px.max(2) - 1;
    let dot_h = stem_w.max(1);
    // Leave a 1-px gap between the stem's bottom and the dot's top so the
    // two glyph pieces read as separate shapes.
    let stem_y1 = (bar_y1 - dot_h - 1).max(bar_y0 + 1);

    for y in bar_y0..stem_y1 {
        for x in stem_x0..stem_x1 {
            blend_pixel(pixels, size, x, y, glyph);
        }
    }

    let dot_y0 = bar_y1 - dot_h;
    for y in dot_y0..bar_y1 {
        for x in stem_x0..stem_x1 {
            blend_pixel(pixels, size, x, y, glyph);
        }
    }
}

/// Desaturate an ARGB32 BE pixmap by mixing every RGB triplet 50% toward
/// mid-grey (128, 128, 128).  Alpha channel preserved.
///
/// Public for unit testing.
#[allow(
    clippy::manual_midpoint,
    reason = "explicit (a+b)/2 keeps the documented rounding behaviour"
)]
pub fn desaturate(pixels: &mut [u8]) {
    for px in pixels.as_chunks_mut::<4>().0 {
        // ARGB BE → bytes [A, R, G, B].
        let r = u16::from(px[1]);
        let g = u16::from(px[2]);
        let b = u16::from(px[3]);
        // Luma-ish mix toward grey (Rec. 601 weights are overkill for a
        // monochrome tray variant — a flat 50/50 read is clearer here).
        // The mean of three channels is the natural per-pixel grey; we
        // then mix each channel 50/50 toward it.
        let grey = (r + g + b) / 3;
        px[1] = u8::try_from((r + grey) / 2).unwrap_or(u8::MAX);
        px[2] = u8::try_from((g + grey) / 2).unwrap_or(u8::MAX);
        px[3] = u8::try_from((b + grey) / 2).unwrap_or(u8::MAX);
    }
}

/// Straight-alpha over-composite `src` onto the pixel at `(x, y)` in the
/// ARGB32 BE pixmap `pixels` of side `size`.
///
/// Out-of-bounds writes are silently dropped (the badge lives near the
/// corner and we don't want a panic from a 1-px rounding error).
fn blend_pixel(pixels: &mut [u8], size: u32, x: i32, y: i32, src: [u8; 4]) {
    if x < 0 || y < 0 || x >= size.cast_signed() || y >= size.cast_signed() {
        return;
    }
    let idx = ((y.cast_unsigned() * size + x.cast_unsigned()) * 4) as usize;
    if idx + 4 > pixels.len() {
        return;
    }
    let dst_a = u32::from(pixels[idx]);
    let src_a = u32::from(src[0]);
    let out_a = src_a + dst_a * (255 - src_a) / 255;
    if out_a == 0 {
        return;
    }
    for i in 0..3 {
        let s = u32::from(src[i + 1]);
        let d = u32::from(pixels[idx + 1 + i]);
        let blended = (s * src_a + d * dst_a * (255 - src_a) / 255) / out_a.max(1);
        // The blend math keeps `blended` ≤ 255, so the truncation is
        // intentional and lossless for our pixel range.
        pixels[idx + 1 + i] = u8::try_from(blended).unwrap_or(u8::MAX);
    }
    pixels[idx] = u8::try_from(out_a).unwrap_or(u8::MAX);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argb(a: u8, r: u8, g: u8, b: u8) -> [u8; 4] {
        [a, r, g, b]
    }

    #[test]
    fn menu_glyphs_have_png_signatures() {
        for glyph in [
            Glyph::Pause,
            Glyph::Play,
            Glyph::DisplayOff,
            Glyph::DisplayOn,
            Glyph::Web,
            Glyph::Exit,
            Glyph::Info,
        ] {
            assert!(
                glyph.png_bytes().starts_with(b"\x89PNG\r\n\x1a\n"),
                "{glyph:?} must contain PNG image data"
            );
        }
    }

    #[test]
    fn desaturate_preserves_alpha_and_greys_rgb() {
        // Fully-opaque bright red: A=255, R=255, G=0, B=0.
        let mut pix = argb(255, 255, 0, 0).to_vec();
        desaturate(&mut pix);
        // Alpha unchanged.
        assert_eq!(pix[0], 255);
        // Mean of (255, 0, 0) is 85.  Each channel becomes (ch + 85) / 2
        // truncated toward zero.
        assert_eq!(pix[1], 170); // R: (255 + 85) / 2 = 170
        assert_eq!(pix[2], 42); // G: (0 + 85) / 2 = 42
        assert_eq!(pix[3], 42); // B: (0 + 85) / 2 = 42
    }

    #[test]
    fn desaturate_handles_transparent_pixels_without_div_zero() {
        // Fully-transparent black.  Alpha stays 0; RGB changes are
        // irrelevant for an invisible pixel but the function must not
        // panic.
        let mut pix = argb(0, 0, 0, 0).to_vec();
        desaturate(&mut pix);
        assert_eq!(pix[0], 0);
    }

    #[test]
    fn desaturate_uses_all_three_color_channels() {
        let mut pixel = argb(80, 90, 120, 60);
        desaturate(&mut pixel);
        assert_eq!(
            pixel,
            argb(80, 90, 105, 75),
            "the grey midpoint must include all three channels without changing alpha"
        );
    }

    #[test]
    fn pause_badge_writes_yellow_in_bottom_right_quadrant() {
        // 24×24 fixture with one fully-opaque white pixel per location.
        let size = 24u32;
        let mut pix = vec![0u8; (size * size * 4) as usize];
        // Seed every pixel to opaque white (A=255, R=255, G=255, B=255).
        for px in pix.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[255, 255, 255, 255]);
        }
        draw_pause_badge(&mut pix, size);
        // Probe a pixel strictly inside the badge fill — not on the
        // 1-px transparent inset border and not on the inner pause
        // bars.  For a 24×24 canvas the badge sits roughly at
        // (13..22, 13..22); the bars occupy y∈15..19.  (14, 14) is in
        // the yellow fill above the bars.
        let px_x = 14u32;
        let px_y = 14u32;
        let idx = ((px_y * size + px_x) * 4) as usize;
        // Yellow fill is [A=255, R=245, G=197, B=24].  Blended over white
        // (the seed), each channel becomes the source's value.  Expect
        // R > 200, G in the 150..230 range, B < 80.
        assert!(
            pix[idx + 1] > 200,
            "R: expected yellow tint, got {}",
            pix[idx + 1]
        );
        assert!(
            pix[idx + 2] > 150 && pix[idx + 2] < 230,
            "G: got {}",
            pix[idx + 2]
        );
        assert!(pix[idx + 3] < 80, "B: got {}", pix[idx + 3]);
    }

    #[test]
    fn pause_badge_leaves_top_left_alone() {
        let size = 24u32;
        let mut pix = vec![0u8; (size * size * 4) as usize];
        for px in pix.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[255, 200, 100, 50]); // opaque orange
        }
        draw_pause_badge(&mut pix, size);
        // Pixel (0, 0) — top-left — must be untouched.
        assert_eq!(pix[0..4], [255, 200, 100, 50]);
    }

    #[test]
    fn pause_badge_has_two_bars_and_an_empty_border() {
        let cases = [
            (22, 14..20, 15..18, [15..16, 17..18]),
            (24, 14..21, 15..19, [15..17, 18..20]),
            (32, 19..29, 20..27, [21..23, 25..27]),
            (48, 26..43, 28..40, [29..33, 36..40]),
        ];
        for (size, fill, rows, bars) in cases {
            let mut pixels = vec![0; size * size * 4];
            draw_pause_badge(&mut pixels, u32::try_from(size).unwrap());
            for (idx, pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
                let (x, y) = (idx % size, idx / size);
                let expected = if rows.contains(&y) && bars.iter().any(|bar| bar.contains(&x)) {
                    argb(255, 33, 33, 33)
                } else if fill.contains(&x) && fill.contains(&y) {
                    argb(255, 245, 197, 24)
                } else {
                    [0; 4]
                };
                assert_eq!(
                    *pixel, expected,
                    "wrong {size}px pause badge pixel ({x}, {y})"
                );
            }
        }
    }

    #[test]
    fn icon_set_load_works_on_linux_only_but_synthesises_on_other_platforms() {
        // The non-Linux path synthesises 1×1 transparent pixmaps; we just
        // verify the loader doesn't panic and produces one entry per
        // size × variant.
        let set = IconSet::load();
        assert_eq!(set.base.len(), SIZES.len());
        assert_eq!(set.paused.len(), SIZES.len());
        assert_eq!(set.failure.len(), SIZES.len());
        assert_eq!(set.unreachable.len(), SIZES.len());
        for (size, bytes) in &set.base {
            assert_eq!(bytes.len(), (*size as usize) * (*size as usize) * 4);
        }
    }

    #[test]
    fn baked_mark_uses_straight_alpha_channels() {
        let set = IconSet::load();
        let (_, pixels) = set.base.first().expect("at least one baked mark size");

        assert!(
            pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel == &[0, 0, 0, 0]),
            "the transparent margin must retain zeroed RGB"
        );
        assert!(
            pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel[0] == u8::MAX),
            "the mark must retain opaque pixels"
        );
        assert!(
            pixels.as_chunks::<4>().0.iter().any(|pixel| {
                let alpha = pixel[0];
                alpha > 0 && alpha < u8::MAX && pixel[1..].iter().any(|&channel| channel > alpha)
            }),
            "a partially transparent straight-alpha pixel must retain a channel above alpha"
        );
    }

    #[test]
    fn failure_badge_writes_red_in_bottom_right_quadrant() {
        // 24×24 fixture with one fully-opaque white pixel per location.
        let size = 24u32;
        let mut pix = vec![0u8; (size * size * 4) as usize];
        for px in pix.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[255, 255, 255, 255]);
        }
        draw_failure_badge(&mut pix, size);
        // Same probe point used by the pause-badge test — inside the
        // badge fill, above the glyph.
        let px_x = 14u32;
        let px_y = 14u32;
        let idx = ((px_y * size + px_x) * 4) as usize;
        // Red fill is [A=255, R=229, G=57, B=53].  Expect a strong red
        // channel and much weaker green/blue.
        assert!(
            pix[idx + 1] > 180,
            "R: expected red tint, got {}",
            pix[idx + 1]
        );
        assert!(pix[idx + 2] < 100, "G: got {}", pix[idx + 2]);
        assert!(pix[idx + 3] < 100, "B: got {}", pix[idx + 3]);
    }

    #[test]
    fn failure_badge_leaves_top_left_alone() {
        let size = 24u32;
        let mut pix = vec![0u8; (size * size * 4) as usize];
        for px in pix.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[255, 200, 100, 50]); // opaque orange
        }
        draw_failure_badge(&mut pix, size);
        // Pixel (0, 0) — top-left — must be untouched.
        assert_eq!(pix[0..4], [255, 200, 100, 50]);
    }

    #[test]
    fn failure_badge_has_a_stem_dot_and_empty_border() {
        let cases = [
            (18, 11..16, 13..14, 12..13, 13..14),
            (22, 14..20, 16..17, 15..16, 17..18),
            (24, 14..21, 17..18, 15..17, 18..19),
            (32, 19..29, 23..25, 20..24, 25..27),
            (48, 26..43, 32..36, 28..35, 36..40),
        ];
        for (size, fill, cols, stem, dot) in cases {
            let mut pixels = vec![0; size * size * 4];
            draw_failure_badge(&mut pixels, u32::try_from(size).unwrap());
            for (idx, pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
                let (x, y) = (idx % size, idx / size);
                let expected = if cols.contains(&x) && (stem.contains(&y) || dot.contains(&y)) {
                    [255; 4]
                } else if fill.contains(&x) && fill.contains(&y) {
                    argb(255, 229, 57, 53)
                } else {
                    [0; 4]
                };
                assert_eq!(
                    *pixel, expected,
                    "wrong {size}px failure badge pixel ({x}, {y})"
                );
            }
        }
    }

    #[test]
    fn blend_pixel_composites_two_translucent_straight_alpha_pixels() {
        let mut pixel = argb(128, 3, 2, 4);
        blend_pixel(&mut pixel, 1, 0, 0, argb(128, 30, 210, 150));

        assert_eq!(
            pixel,
            argb(191, 21, 141, 101),
            "straight-alpha compositing must preserve both pixels' visible contributions"
        );
    }

    #[test]
    fn blend_pixel_handles_large_translucent_channel_products() {
        let mut pixel = argb(128, 150, 2, 4);
        blend_pixel(&mut pixel, 1, 0, 0, argb(128, 30, 210, 150));

        assert_eq!(pixel, argb(191, 70, 141, 101));
    }

    #[test]
    fn blend_pixel_drops_coordinates_outside_the_square() {
        for (x, y) in [(-1, 0), (0, -1), (2, 0), (0, 2)] {
            let mut pixels = [0; 20];
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                blend_pixel(&mut pixels, 2, x, y, [255; 4]);
            }));
            assert!(
                outcome.is_ok(),
                "out-of-bounds pixel ({x}, {y}) must not panic"
            );
            assert_eq!(
                pixels, [0; 20],
                "out-of-bounds pixel ({x}, {y}) must not write"
            );
        }
    }

    #[test]
    fn blend_pixel_drops_writes_past_the_buffer() {
        let mut pixels = [0; 7];
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            blend_pixel(&mut pixels, 2, 1, 0, [255; 4]);
        }));
        assert!(
            outcome.is_ok(),
            "a partial destination pixel must not panic"
        );
        assert_eq!(
            pixels, [0; 7],
            "a partial destination pixel must not change"
        );
    }

    /// Icon blobs must be baked into the binary at compile time, not read
    /// from the filesystem at runtime.  Cargo sets `OUT_DIR` during build
    /// and test runs but never for an installed binary — an `IconSet::load`
    /// that reads `OUT_DIR` at runtime panics with `"OUT_DIR set at build
    /// time: NotPresent"` the moment the operator runs `dormant-tray`
    /// outside a cargo build context.  This test simulates that by
    /// stripping the env var before calling `load` and verifies the
    /// loader has no runtime filesystem dependency on the build tree.
    #[test]
    fn load_does_not_depend_on_out_dir_at_runtime() {
        // `std::env::set_var` / `remove_var` are `unsafe` in Rust 2024
        // because they race with other threads' reads of `env::*`.  This
        // test runs single-threaded against the process env; the only
        // other reader in `cargo test`'s libtest harness is
        // `AssertUnwindSafe` capturing `IconSet::load`'s panic — and
        // `IconSet::load` does not read `OUT_DIR` once this fix lands.
        let prev = std::env::var_os("OUT_DIR");
        unsafe {
            std::env::remove_var("OUT_DIR");
        }

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(IconSet::load));

        // Restore OUT_DIR regardless of outcome so we don't pollute
        // sibling tests that might rely on it (they don't today, but
        // keep the contract honest).
        unsafe {
            match prev {
                Some(v) => std::env::set_var("OUT_DIR", v),
                None => std::env::remove_var("OUT_DIR"),
            }
        }

        let set = result.unwrap_or_else(|_| {
            panic!(
                "IconSet::load panicked with OUT_DIR removed — runtime OUT_DIR dependency still present"
            );
        });

        // Every (state, size) slot must be present and the right size.
        for variant in [&set.base, &set.paused, &set.failure, &set.unreachable] {
            assert_eq!(variant.len(), SIZES.len(), "wrong variant entry count");
            for (size, bytes) in variant {
                assert_eq!(
                    bytes.len(),
                    (*size as usize) * (*size as usize) * 4,
                    "wrong blob length for size {size}"
                );
                assert_ne!(bytes.len(), 0, "blob for size {size} is empty");
            }
        }
    }
}
