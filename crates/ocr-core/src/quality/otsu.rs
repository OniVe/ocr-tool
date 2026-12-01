//! Shared Otsu threshold used by orientation detection and page coverage.
//!
//! Keeping it over a histogram (rather than an image type) lets the PDF crate
//! and the app crate share the exact same threshold without adding an image
//! dependency to `ocr-core`.

/// Return the intensity threshold for `ink = pixel < threshold`.
pub fn otsu_threshold(histogram: &[u64; 256]) -> u8 {
    let total: u64 = histogram.iter().sum();
    if total == 0 {
        return 128;
    }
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
            threshold = (value as u16 + 1).min(255) as u8;
        }
    }
    threshold
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bimodal_histogram_finds_the_gap() {
        let mut histogram = [0u64; 256];
        histogram[10] = 100;
        histogram[240] = 100;
        let threshold = otsu_threshold(&histogram);
        assert!(threshold > 10 && threshold <= 240, "{threshold}");
    }

    #[test]
    fn empty_histogram_uses_a_safe_default() {
        assert_eq!(otsu_threshold(&[0; 256]), 128);
    }
}
