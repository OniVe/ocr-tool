//! Page orientation for OCR.
//!
//! Scanned documents are frequently stored sideways: the page is landscape in
//! the PDF media box (or a portrait page contains a rotated bitmap) and the
//! text runs vertically. Sending such a page unrotated to the model loses
//! tables and totals, so the renderer resolves an orientation before JPEG
//! encoding.
//!
//! Auto-detection is deliberately conservative and cheap:
//!
//! 1. the page is downscaled so the long side is at most
//!    [`MAX_ANALYSIS_SIDE`] pixels;
//! 2. grayscale + Otsu threshold (fallback 128) marks ink;
//! 3. if the variance of per-column ink counts dominates the variance of
//!    per-row counts, the text lines are vertical and the page is rotated 90°
//!    counterclockwise;
//! 4. otherwise the baseline score of horizontal ink bands distinguishes
//!    upright text (sharp bottom edge) from upside-down text (sharp top edge).
//!
//! A manual [`Rotation`] never runs the detector.

use image::{GrayImage, Luma, RgbImage};
use ocr_core::Rotation;

/// Long side of the grayscale analysis image.
const MAX_ANALYSIS_SIDE: u32 = 1000;
/// `col_var > 2.5 * row_var` means vertical text lines.
const SIDEWAYS_RATIO: f64 = 2.5;
/// Baseline scores below this are treated as upside down.
const UPSIDE_DOWN_SCORE: f64 = -0.15;
/// A page with less ink than this is treated as blank.
const MIN_INK_FRACTION: f64 = 0.002;
/// The baseline score needs several text bands to be meaningful.
const MIN_BANDS: usize = 3;

/// Measurements of one rendered page, exposed for diagnostics and tests.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OrientationStats {
    pub width: u32,
    pub height: u32,
    pub row_variance: f64,
    pub col_variance: f64,
    /// `(bottom edge - top edge) / top edge` over horizontal ink bands.
    pub baseline_score: f64,
    pub ink_fraction: f64,
    pub bands: usize,
}

/// Apply a concrete rotation. [`Rotation::Auto`] is a no-op here: resolve it
/// first with [`resolve_rotation`] or [`orient_image`].
pub fn rotate_image(image: &RgbImage, rotation: Rotation) -> RgbImage {
    match rotation {
        Rotation::Ccw90 => image::imageops::rotate270(image),
        Rotation::Cw90 => image::imageops::rotate90(image),
        Rotation::Half => image::imageops::rotate180(image),
        Rotation::None | Rotation::Auto => image.clone(),
    }
}

/// Resolve the requested rotation: manual values pass through untouched, only
/// [`Rotation::Auto`] runs the detector.
pub fn resolve_rotation(image: &RgbImage, requested: Rotation) -> Rotation {
    if requested.is_auto() {
        detect_rotation(image)
    } else {
        requested
    }
}

/// Rotate an image according to `requested` and return the concrete rotation
/// that was applied (`Rotation::None` means unchanged).
pub fn orient_image(image: RgbImage, requested: Rotation) -> (RgbImage, Rotation) {
    let rotation = resolve_rotation(&image, requested);
    if rotation == Rotation::None {
        (image, Rotation::None)
    } else {
        (rotate_image(&image, rotation), rotation)
    }
}

/// Detect the orientation of a rendered page. Only `None`, `Ccw90` and `Half`
/// can be returned: auto mode assumes a sideways scan needs the common 90°
/// counterclockwise correction and leaves the clockwise case to
/// `--rotate right`.
pub fn detect_rotation(image: &RgbImage) -> Rotation {
    let stats = analyze_orientation(image);
    if stats.ink_fraction < MIN_INK_FRACTION {
        return Rotation::None;
    }
    if stats.col_variance > SIDEWAYS_RATIO * stats.row_variance {
        return Rotation::Ccw90;
    }
    if stats.bands >= MIN_BANDS && stats.baseline_score < UPSIDE_DOWN_SCORE {
        return Rotation::Half;
    }
    Rotation::None
}

/// Measure the page used by the detector.
pub fn analyze_orientation(image: &RgbImage) -> OrientationStats {
    let (width, height, sample) = downscale(image);
    let gray = to_gray(&sample);
    let ink = otsu_ink(&gray);

    let pixels = (width as u64 * height as u64).max(1);
    let mut ink_total = 0u64;
    let mut rows = vec![0f64; height as usize];
    let mut columns = vec![0f64; width as usize];
    for (x, y, value) in ink.enumerate_pixels() {
        if value.0[0] != 0 {
            ink_total += 1;
            rows[y as usize] += 1.0;
            columns[x as usize] += 1.0;
        }
    }
    let ink_fraction = ink_total as f64 / pixels as f64;
    let row_variance = variance(&rows);
    let col_variance = variance(&columns);
    let (baseline_score, bands) = baseline_score(&rows);

    OrientationStats {
        width,
        height,
        row_variance,
        col_variance,
        baseline_score,
        ink_fraction,
        bands,
    }
}

fn downscale(image: &RgbImage) -> (u32, u32, RgbImage) {
    let (width, height) = image.dimensions();
    let long_side = width.max(height);
    if long_side <= MAX_ANALYSIS_SIDE {
        return (width, height, image.clone());
    }
    let factor = MAX_ANALYSIS_SIDE as f64 / long_side as f64;
    let new_width = ((width as f64 * factor).round() as u32).max(1);
    let new_height = ((height as f64 * factor).round() as u32).max(1);
    let resized = image::imageops::resize(
        image,
        new_width,
        new_height,
        image::imageops::FilterType::Triangle,
    );
    (new_width, new_height, resized)
}

fn to_gray(image: &RgbImage) -> GrayImage {
    let mut gray = GrayImage::new(image.width(), image.height());
    for (x, y, pixel) in image.enumerate_pixels() {
        let [r, g, b] = pixel.0;
        let luma = (0.299 * r as f64 + 0.587 * g as f64 + 0.114 * b as f64).round() as u8;
        gray.put_pixel(x, y, Luma([luma]));
    }
    gray
}

/// Otsu threshold and the ink mask (`pixel < threshold`). A flat histogram
/// falls back to 128, which leaves an all-white page empty and an all-black
/// page fully inked.
fn otsu_ink(gray: &GrayImage) -> GrayImage {
    let mut histogram = [0u64; 256];
    for pixel in gray.pixels() {
        histogram[pixel.0[0] as usize] += 1;
    }
    let total: u64 = gray.width() as u64 * gray.height() as u64;
    let sum: f64 = histogram
        .iter()
        .enumerate()
        .map(|(value, count)| value as f64 * *count as f64)
        .sum();

    let mut best = 0.0;
    let mut threshold = 128u8;
    let mut weight_background = 0u64;
    let mut sum_background = 0.0;
    for value in 0..256 {
        weight_background += histogram[value];
        if weight_background == 0 {
            continue;
        }
        let weight_foreground = total - weight_background;
        if weight_foreground == 0 {
            break;
        }
        sum_background += value as f64 * histogram[value] as f64;
        let mean_background = sum_background / weight_background as f64;
        let mean_foreground = (sum - sum_background) / weight_foreground as f64;
        let between = weight_background as f64
            * weight_foreground as f64
            * (mean_background - mean_foreground).powi(2);
        if between > best {
            best = between;
            // `ink = pixel < threshold`: the first foreground intensity.
            threshold = (value as u16 + 1).min(255) as u8;
        }
    }

    let mut ink = GrayImage::new(gray.width(), gray.height());
    for (x, y, pixel) in gray.enumerate_pixels() {
        if pixel.0[0] < threshold {
            ink.put_pixel(x, y, Luma([255]));
        }
    }
    ink
}

fn variance(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mean = values.iter().sum::<f64>() / values.len() as f64;
    values
        .iter()
        .map(|value| (value - mean).powi(2))
        .sum::<f64>()
        / values.len() as f64
}

/// Score the horizontal ink bands of the upright candidate.
///
/// Each contiguous band of rows with ink is a text line or a rule. Upright text
/// starts with a ragged top edge (ascenders, capitals) and ends on a sharp
/// baseline, so the last row has more ink than the first. Upside-down text
/// swaps the two. The score is normalised by the top edges so that it does not
/// depend on the page width:
///
/// `sum(bottom_edge - top_edge) / sum(top_edge)`
fn baseline_score(rows: &[f64]) -> (f64, usize) {
    let mut top = 0.0;
    let mut bottom = 0.0;
    let mut bands = 0usize;
    let mut y = 0usize;
    while y < rows.len() {
        if rows[y] <= 0.0 {
            y += 1;
            continue;
        }
        let start = y;
        while y < rows.len() && rows[y] > 0.0 {
            y += 1;
        }
        let end = y - 1;
        bands += 1;
        top += rows[start];
        bottom += rows[end];
    }
    let score = if top > 0.0 { (bottom - top) / top } else { 0.0 };
    (score, bands)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;

    fn white(width: u32, height: u32) -> RgbImage {
        RgbImage::from_pixel(width, height, Rgb([255, 255, 255]))
    }

    fn black(image: &mut RgbImage, x0: u32, y0: u32, x1: u32, y1: u32) {
        for y in y0..y1 {
            for x in x0..x1 {
                image.put_pixel(x, y, Rgb([0, 0, 0]));
            }
        }
    }

    /// Three horizontal bands with a ragged top and a sharp bottom, like
    /// upright text lines.
    fn text_like_page(width: u32, height: u32, upside_down: bool) -> RgbImage {
        let mut image = white(width, height);
        for band in 0..3 {
            let y0 = 20 + band * 35;
            black(&mut image, 20, y0, 60, y0 + 1);
            black(&mut image, 20, y0 + 1, 160, y0 + 11);
            black(&mut image, 20, y0 + 11, 160, y0 + 12);
        }
        if upside_down {
            image::imageops::rotate180(&image)
        } else {
            image
        }
    }

    #[test]
    fn ccw_rotation_moves_the_top_left_corner_to_the_bottom_left() {
        let mut image = white(3, 2);
        image.put_pixel(0, 0, Rgb([255, 0, 0]));
        let rotated = rotate_image(&image, Rotation::Ccw90);
        assert_eq!((rotated.width(), rotated.height()), (2, 3));
        assert_eq!(rotated.get_pixel(0, 2).0, [255, 0, 0]);
        assert_eq!(rotated.get_pixel(1, 0).0, [255, 255, 255]);
    }

    #[test]
    fn cw_rotation_moves_the_top_left_corner_to_the_top_right() {
        let mut image = white(3, 2);
        image.put_pixel(0, 0, Rgb([255, 0, 0]));
        let rotated = rotate_image(&image, Rotation::Cw90);
        assert_eq!((rotated.width(), rotated.height()), (2, 3));
        assert_eq!(rotated.get_pixel(1, 0).0, [255, 0, 0]);
        assert_eq!(rotated.get_pixel(0, 2).0, [255, 255, 255]);
    }

    #[test]
    fn half_rotation_keeps_the_size_and_moves_the_corner_to_the_opposite_side() {
        let mut image = white(3, 2);
        image.put_pixel(0, 0, Rgb([255, 0, 0]));
        let rotated = rotate_image(&image, Rotation::Half);
        assert_eq!((rotated.width(), rotated.height()), (3, 2));
        assert_eq!(rotated.get_pixel(2, 1).0, [255, 0, 0]);
    }

    #[test]
    fn horizontal_stripes_stay_upright() {
        let mut image = white(200, 100);
        for band in 0..3 {
            black(&mut image, 0, 10 + band * 30, 200, 20 + band * 30);
        }
        assert_eq!(detect_rotation(&image), Rotation::None);
    }

    #[test]
    fn vertical_stripes_are_sideways_and_rotate_counterclockwise() {
        let mut image = white(200, 100);
        for band in 0..3 {
            black(&mut image, 10 + band * 30, 0, 20 + band * 30, 100);
        }
        let stats = analyze_orientation(&image);
        assert!(
            stats.col_variance > SIDEWAYS_RATIO * stats.row_variance,
            "{stats:?}"
        );
        assert_eq!(detect_rotation(&image), Rotation::Ccw90);
    }

    #[test]
    fn upright_text_like_bands_are_not_flipped() {
        let image = text_like_page(200, 150, false);
        let stats = analyze_orientation(&image);
        assert!(stats.baseline_score > 0.0, "{stats:?}");
        assert_eq!(detect_rotation(&image), Rotation::None);
    }

    #[test]
    fn upside_down_text_like_bands_are_detected() {
        let image = text_like_page(200, 150, true);
        let stats = analyze_orientation(&image);
        assert!(stats.baseline_score < UPSIDE_DOWN_SCORE, "{stats:?}");
        assert_eq!(detect_rotation(&image), Rotation::Half);
    }

    #[test]
    fn blank_page_is_left_alone() {
        let image = white(300, 200);
        let stats = analyze_orientation(&image);
        assert_eq!(stats.ink_fraction, 0.0);
        assert_eq!(detect_rotation(&image), Rotation::None);
    }

    #[test]
    fn manual_rotation_bypasses_detection() {
        let mut sideways = white(200, 100);
        for band in 0..3 {
            black(&mut sideways, 10 + band * 30, 0, 20 + band * 30, 100);
        }
        assert_eq!(resolve_rotation(&sideways, Rotation::Auto), Rotation::Ccw90);
        for manual in [
            Rotation::None,
            Rotation::Ccw90,
            Rotation::Cw90,
            Rotation::Half,
        ] {
            assert_eq!(resolve_rotation(&sideways, manual), manual);
        }
    }

    #[test]
    fn orient_image_reports_the_applied_rotation_and_swaps_the_size() {
        let mut sideways = white(200, 100);
        for band in 0..3 {
            black(&mut sideways, 10 + band * 30, 0, 20 + band * 30, 100);
        }
        let (rotated, applied) = orient_image(sideways, Rotation::Auto);
        assert_eq!(applied, Rotation::Ccw90);
        assert_eq!((rotated.width(), rotated.height()), (100, 200));

        let (same, applied) = orient_image(white(20, 10), Rotation::Cw90);
        assert_eq!(applied, Rotation::Cw90);
        assert_eq!((same.width(), same.height()), (10, 20));
    }

    #[test]
    fn analysis_downscales_large_pages() {
        let image = white(4000, 3000);
        let stats = analyze_orientation(&image);
        assert_eq!((stats.width, stats.height), (1000, 750));
    }
}
