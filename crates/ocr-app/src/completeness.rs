//! P0 completeness layer: page coverage, block text density, model health,
//! table completeness and required requisites.
//!
//! Everything here works on the first-pass page JPEG, parsed layout blocks and
//! the model response metadata. It never calls the OCR server.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use image::{Rgb, RgbImage};
use ocr_core::{
    detect_table_columns, html_table_grid, otsu_threshold, CompletenessPage, CompletenessReport,
    FieldKind, LayoutBlock, QualityReport, QualitySettings, QualityStatus, TableGrid,
    UncoveredRegion,
};

use crate::quality::PageQualityInput;

const MAX_THUMBNAIL_SIDE: u32 = 1000;
const BLOCK_PADDING: u32 = 6;
const MIN_REGION_PIXELS: usize = 8;
const MIN_REGION_AREA_FRACTION: f64 = 0.001;
const MIN_REGION_INK_FRACTION: f64 = 0.0005;

pub struct CompletenessOutcome {
    pub report: CompletenessReport,
    pub files: Vec<String>,
}

pub(crate) struct CoverageMetrics {
    pub(crate) ink_fraction: f64,
    pub(crate) covered_ink_fraction: f64,
    pub(crate) regions: Vec<UncoveredRegion>,
    pub(crate) overlay: RgbImage,
}

/// Run all completeness checks. `page_jpegs` must be parallel to `pages`; a
/// missing JPEG simply skips the coverage signal for that page.
pub fn analyze_completeness(
    pages: &[PageQualityInput],
    page_jpegs: &[&[u8]],
    report: &QualityReport,
    settings: &QualitySettings,
    output_dir: &Path,
    stem: &str,
) -> Result<CompletenessOutcome> {
    if !settings.completeness {
        return Ok(CompletenessOutcome {
            report: CompletenessReport {
                status: QualityStatus::Pass,
                pages: Vec::new(),
                reasons: Vec::new(),
            },
            files: Vec::new(),
        });
    }

    let missing_fields = document_missing_fields(report, pages);
    let mut completions = Vec::new();
    let mut files = Vec::new();
    let mut reasons = Vec::new();

    for (index, page) in pages.iter().enumerate() {
        let coverage = page_jpegs
            .get(index)
            .filter(|jpeg| !jpeg.is_empty())
            .map(|jpeg| analyze_coverage(jpeg, page.width, page.height, &page.blocks))
            .transpose()?;
        let (ink_fraction, covered_ink_fraction, uncovered_regions, overlay) =
            if let Some(coverage) = coverage {
                (
                    coverage.ink_fraction,
                    coverage.covered_ink_fraction,
                    coverage.regions,
                    Some(coverage.overlay),
                )
            } else {
                (0.0, 1.0, Vec::new(), None)
            };

        let mut coverage_image = None;
        if let Some(overlay) = overlay {
            if settings.coverage_image {
                let file_name = format!("{stem}_quality_cover_p{}.png", page.page_number);
                let path = output_dir.join(&file_name);
                overlay
                    .save(&path)
                    .with_context(|| format!("cannot write {}", path.display()))?;
                files.push(path.display().to_string());
                coverage_image = Some(file_name);
            }
        }

        let text_density_warnings = text_density_warnings(page);
        let table_image = page_jpegs
            .get(index)
            .filter(|jpeg| !jpeg.is_empty())
            .and_then(|jpeg| image::load_from_memory(jpeg).ok())
            .map(|image| image.to_rgb8());
        let table_issues = table_issues(page, table_image.as_ref());
        let model_health = model_health(page, ink_fraction);
        let mut page_missing = Vec::new();
        if index == 0 {
            page_missing = missing_fields.clone();
        }

        let completion = CompletenessPage {
            page: page.page_number,
            ink_fraction,
            covered_ink_fraction,
            uncovered_regions,
            text_density_warnings,
            model_health,
            table_issues,
            missing_fields: page_missing,
            coverage_image,
        };
        let status = completion.status();
        if status != QualityStatus::Pass {
            reasons.push(format!(
                "page {}: coverage {:.1}%, {} region(s)",
                page.page_number,
                covered_ink_fraction * 100.0,
                completion.uncovered_regions.len()
            ));
        }
        completions.push(completion);
    }

    let status = if completions
        .iter()
        .any(|page| page.status() == QualityStatus::Fail)
    {
        QualityStatus::Fail
    } else if completions
        .iter()
        .any(|page| page.status() == QualityStatus::Warn)
    {
        QualityStatus::Warn
    } else {
        QualityStatus::Pass
    };

    Ok(CompletenessOutcome {
        report: CompletenessReport {
            status,
            pages: completions,
            reasons,
        },
        files,
    })
}

fn document_missing_fields(report: &QualityReport, pages: &[PageQualityInput]) -> Vec<String> {
    let text_chars: usize = pages
        .iter()
        .flat_map(|page| page.blocks.iter())
        .map(|block| block.text.trim().chars().count())
        .sum();
    let has_table = pages.iter().any(|page| {
        page.blocks
            .iter()
            .any(|block| block.label.eq_ignore_ascii_case("table"))
    });
    if text_chars < 20 && !has_table {
        // Blank/minimal pages cannot have meaningful requisites.
        return Vec::new();
    }
    let lower: String = pages
        .iter()
        .flat_map(|page| page.blocks.iter())
        .map(|block| block.text.to_lowercase())
        .collect::<Vec<_>>()
        .join(" ");
    let looks_financial = has_table
        || ["инн", "кпп", "счет", "счёт", "упд", "акт", "накладная"]
            .iter()
            .any(|keyword| lower.contains(keyword));
    if !looks_financial {
        return Vec::new();
    }
    let mut missing = Vec::new();
    let has = |kind: FieldKind| report.fields.contains_key(kind.as_str());
    for (kind, label) in [
        (FieldKind::SellerInn, "seller_inn"),
        (FieldKind::BuyerInn, "buyer_inn"),
    ] {
        if !has(kind) {
            missing.push(label.to_string());
        }
    }
    for (inn_kind, kpp_kind, label) in [
        (FieldKind::SellerInn, FieldKind::SellerKpp, "seller_kpp"),
        (FieldKind::BuyerInn, FieldKind::BuyerKpp, "buyer_kpp"),
    ] {
        if let Some(inn) = report.fields.get(inn_kind.as_str()) {
            let digits = inn.value.chars().filter(|ch| ch.is_ascii_digit()).count();
            if digits == 10 && !has(kpp_kind) {
                missing.push(label.to_string());
            }
        }
    }

    let looks_like_invoice = lower.contains("счет-фактура")
        || lower.contains("счёт-фактура")
        || lower.contains("упд")
        || lower.contains("универсальный передаточный документ");
    if looks_like_invoice {
        if !has(FieldKind::InvoiceNumber) {
            missing.push("invoice_number".to_string());
        }
        if !has(FieldKind::InvoiceDate) {
            missing.push("invoice_date".to_string());
        }
    }

    if has_table
        && !report
            .checks
            .iter()
            .any(|check| check.id == "table_total" || check.id.ends_with("_total"))
        && !pages_have_totals_row(pages)
    {
        missing.push("table_totals".to_string());
    }
    missing
}

fn pages_have_totals_row(pages: &[PageQualityInput]) -> bool {
    pages
        .iter()
        .flat_map(|page| page.blocks.iter())
        .filter(|block| block.label.eq_ignore_ascii_case("table"))
        .filter_map(|block| html_table_grid(&block.content))
        .any(|grid| {
            (0..grid.height()).any(|row| {
                let text = first_text(&grid, row).to_lowercase();
                text.contains("всего") || text.contains("итого") || text.contains("к оплате")
            })
        })
}

fn text_density_warnings(page: &PageQualityInput) -> Vec<String> {
    let page_area = page.width as f64 * page.height as f64;
    if page_area <= 0.0 {
        return Vec::new();
    }
    let mut densities = Vec::new();
    for block in &page.blocks {
        if !is_text_like(&block.label) {
            continue;
        }
        let area = bbox_area(block.bbox);
        let chars = block.text.trim().chars().count();
        if area > 0.0 && chars >= 5 {
            densities.push(chars as f64 / area);
        }
    }
    densities.sort_by(|left, right| left.partial_cmp(right).unwrap_or(Ordering::Equal));
    let median = if densities.is_empty() {
        0.0
    } else {
        densities[densities.len() / 2]
    };

    let mut warnings = Vec::new();
    for (index, block) in page.blocks.iter().enumerate() {
        if !is_text_like(&block.label) {
            continue;
        }
        let area = bbox_area(block.bbox);
        if area < page_area * 0.01 {
            continue;
        }
        let chars = block.text.trim().chars().count();
        let density = chars as f64 / area;
        if chars < 5 {
            // The model sometimes emits an empty block over text that another
            // block already recognized; do not report that as missed text.
            if overlaps_text_block(page, index, block.bbox) {
                continue;
            }
            warnings.push(format!(
                "block p{}-{:02}: {}x{} px, {} chars",
                page.page_number,
                index + 1,
                block.bbox[2].saturating_sub(block.bbox[0]),
                block.bbox[3].saturating_sub(block.bbox[1]),
                chars
            ));
        } else if median > 0.0 && density < median * 0.2 {
            warnings.push(format!(
                "block p{}-{:02}: low text density ({:.1}% of page median)",
                page.page_number,
                index + 1,
                density / median * 100.0
            ));
        }
    }
    warnings
}

fn overlaps_text_block(page: &PageQualityInput, index: usize, bbox: [u32; 4]) -> bool {
    let area = bbox_area(bbox);
    if area <= 0.0 {
        return false;
    }
    page.blocks.iter().enumerate().any(|(other_index, other)| {
        other_index != index
            && is_text_like(&other.label)
            && other.text.trim().chars().count() >= 5
            && intersection_area(bbox, other.bbox) >= area * 0.3
    })
}

fn intersection_area(left: [u32; 4], right: [u32; 4]) -> f64 {
    let width = left[2].min(right[2]).saturating_sub(left[0].max(right[0]));
    let height = left[3].min(right[3]).saturating_sub(left[1].max(right[1]));
    width as f64 * height as f64
}

fn table_issues(page: &PageQualityInput, image: Option<&RgbImage>) -> Vec<String> {
    let mut issues = Vec::new();
    for (index, block) in page.blocks.iter().enumerate() {
        if !block.label.eq_ignore_ascii_case("table") {
            continue;
        }
        let id = format!("p{}-{:02}", page.page_number, index + 1);
        let Some(grid) = html_table_grid(&block.content) else {
            issues.push(format!("fail:{id}: unparseable table"));
            continue;
        };
        let columns = detect_table_columns(&grid);
        // Line projection is reliable on long financial tables; on short or
        // heavily wrapped tables text lines look like rules. Keep it
        // precision-first and only apply the missing-row signal there.
        if columns.is_some() && grid.height() >= 10 {
            if let Some(expected) = image
                .and_then(|image| expected_table_rows(image, block.bbox, page.width, page.height))
            {
                let parsed = grid.height();
                if expected > parsed + 1 {
                    issues.push(format!(
                        "{id}: possible missing table rows: expected {expected}, parsed {parsed}"
                    ));
                }
            }
        }
        let header_rows = columns.map(|columns| columns.header_rows).unwrap_or(1);
        if !grid
            .rows
            .iter()
            .take(header_rows.min(grid.height()))
            .any(|row| row.iter().flatten().any(|cell| cell.header))
        {
            issues.push(format!("{id}: no header row"));
        }
        let has_totals = (0..grid.height()).any(|row| {
            let text = first_text(&grid, row).to_lowercase();
            text.contains("всего") || text.contains("итого") || text.contains("к оплате")
        });
        if !has_totals {
            issues.push(format!("{id}: no totals row"));
        }
        for row in header_rows..grid.height() {
            let total_row = {
                let text = first_text(&grid, row).to_lowercase();
                text.contains("всего") || text.contains("итого") || text.contains("к оплате")
            };
            let origin_width: usize = grid.rows[row]
                .iter()
                .flatten()
                .map(|cell| cell.colspan as usize)
                .sum();
            if origin_width != grid.width() && !total_row {
                issues.push(format!(
                    "{id}: inconsistent column count row {} ({} of {})",
                    row + 1,
                    origin_width,
                    grid.width()
                ));
            }
            if total_row {
                continue;
            }
            let Some(columns) = columns else {
                continue;
            };
            for column in [
                columns.quantity,
                columns.price,
                columns.total,
                columns.vat_amount,
                columns.total_with_vat,
                columns.vat_rate,
            ]
            .into_iter()
            .flatten()
            {
                let Some(cell) = grid.rows[row][column].as_ref() else {
                    continue;
                };
                let text = cell.text.trim();
                if text.is_empty() || is_placeholder(text) {
                    issues.push(format!(
                        "{id}: empty numeric cell r{}c{}",
                        row + 1,
                        column + 1
                    ));
                }
            }
        }
    }
    issues
}

fn model_health(page: &PageQualityInput, ink_fraction: f64) -> Vec<String> {
    let mut health = Vec::new();
    if let Some(reason) = page.finish_reason.as_deref() {
        // llama-server can report `length` for a response that reached the
        // token budget but still closed every HTML block cleanly. Treat that as
        // complete; a genuinely truncated answer usually ends mid-tag/mid-word.
        let structurally_closed = page
            .blocks
            .last()
            .map(|block| {
                let content = block.content.trim_end();
                content.ends_with('>')
                    && content.matches('<').count() == content.matches('>').count()
            })
            .unwrap_or(false);
        if reason.eq_ignore_ascii_case("length") && !structurally_closed {
            health.push("output truncated by token limit (finish_reason=length)".to_string());
        }
    }
    let chars: usize = page
        .blocks
        .iter()
        .map(|block| block.text.trim().chars().count())
        .sum();
    if page.blocks.is_empty() && ink_fraction > 0.005 {
        health.push("fail:blank model page with ink on the page".to_string());
        return health;
    }
    if page.blocks.len() == 1
        && page.blocks[0].label == "block"
        && page.blocks[0].bbox == [0, 0, page.width, page.height]
    {
        health.push("model ignored layout (no layout divs)".to_string());
    }
    if ink_fraction > 0.005 && chars > 0 && chars < 20 {
        health.push(format!("very short text for an inked page ({chars} chars)"));
    }

    let lines: Vec<&str> = page
        .blocks
        .iter()
        .map(|block| block.text.trim())
        .filter(|text| !text.is_empty())
        .collect();
    if chars > 200 && !lines.is_empty() {
        let unique = lines
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len();
        let ratio = unique as f64 / lines.len() as f64;
        if ratio < 0.6 {
            health.push(format!(
                "possible repetition/degradation (unique line ratio {ratio:.2})"
            ));
        }
    }
    health
}

pub(crate) fn analyze_coverage(
    jpeg: &[u8],
    page_width: u32,
    page_height: u32,
    blocks: &[LayoutBlock],
) -> Result<CoverageMetrics> {
    let decoded = image::load_from_memory(jpeg)
        .context("cannot decode the page JPEG for coverage")?
        .to_rgb8();
    let (thumb_width, thumb_height) = thumbnail_size(decoded.width(), decoded.height());
    let thumb = image::imageops::resize(
        &decoded,
        thumb_width,
        thumb_height,
        image::imageops::FilterType::Triangle,
    );
    let mut histogram = [0u64; 256];
    let mut gray = vec![0u8; (thumb_width * thumb_height) as usize];
    for (index, pixel) in thumb.pixels().enumerate() {
        let value =
            ((pixel[0] as u32 * 299 + pixel[1] as u32 * 587 + pixel[2] as u32 * 114) / 1000) as u8;
        gray[index] = value;
        histogram[value as usize] += 1;
    }
    let threshold = otsu_threshold(&histogram);
    let mut ink = vec![false; gray.len()];
    let mut total_ink = 0usize;
    for (index, value) in gray.iter().enumerate() {
        if *value < threshold {
            ink[index] = true;
            total_ink += 1;
        }
    }
    let thumb_pixels = (thumb_width * thumb_height) as f64;
    let ink_fraction = total_ink as f64 / thumb_pixels.max(1.0);

    let mut covered = vec![false; gray.len()];
    for block in blocks {
        fill_scaled_bbox(
            &mut covered,
            thumb_width,
            thumb_height,
            page_width,
            page_height,
            block.bbox,
            BLOCK_PADDING,
        );
    }
    // Printed form rules and table borders are ink but not text. Remove
    // thin-line components from the coverage denominator so a clean UPD form is
    // not reported as 80% covered just because its printed rules are unboxed.
    let mut line_noise = vec![false; gray.len()];
    let mut ink_visited = vec![false; gray.len()];
    for index in 0..ink.len() {
        if !ink[index] || ink_visited[index] {
            continue;
        }
        let component = collect_component(&ink, &mut ink_visited, index, thumb_width, thumb_height);
        if component.is_line_noise() {
            for pixel in &component.indices {
                line_noise[*pixel] = true;
            }
        }
    }
    let meaningful_ink =
        total_ink.saturating_sub(line_noise.iter().filter(|noise| **noise).count());

    let mut uncovered = vec![false; gray.len()];
    let mut meaningful_uncovered = 0usize;
    for index in 0..gray.len() {
        if ink[index] && !covered[index] {
            uncovered[index] = true;
            if !line_noise[index] {
                meaningful_uncovered += 1;
            }
        }
    }
    let covered_ink_fraction = if meaningful_ink == 0 {
        1.0
    } else {
        1.0 - meaningful_uncovered as f64 / meaningful_ink as f64
    };

    let mut visited = vec![false; gray.len()];
    let mut regions = Vec::new();
    let mut overlay = thumb.clone();
    for block in blocks {
        draw_scaled_rect(
            &mut overlay,
            thumb_width,
            thumb_height,
            page_width,
            page_height,
            block.bbox,
            Rgb([0, 170, 0]),
        );
    }
    for index in 0..uncovered.len() {
        if !uncovered[index] || visited[index] {
            continue;
        }
        let component =
            collect_component(&uncovered, &mut visited, index, thumb_width, thumb_height);
        if component.pixels < MIN_REGION_PIXELS || component.is_line_noise() {
            continue;
        }
        let area = component.bbox_area() as f64;
        if area < thumb_pixels * MIN_REGION_AREA_FRACTION {
            continue;
        }
        if component.width() <= 1 || component.height() <= 1 {
            continue;
        }
        let ink_fraction = component.pixels as f64 / thumb_pixels.max(1.0);
        if ink_fraction < MIN_REGION_INK_FRACTION {
            continue;
        }
        let page_bbox = [
            scale_coord(component.x0, thumb_width, page_width),
            scale_coord(component.y0, thumb_height, page_height),
            scale_coord(component.x1, thumb_width, page_width),
            scale_coord(component.y1, thumb_height, page_height),
        ];
        draw_rect(
            &mut overlay,
            [
                component.x0 as i32,
                component.y0 as i32,
                component.x1 as i32,
                component.y1 as i32,
            ],
            Rgb([220, 0, 0]),
        );
        regions.push(UncoveredRegion {
            bbox: page_bbox,
            ink_fraction,
        });
    }

    Ok(CoverageMetrics {
        ink_fraction,
        covered_ink_fraction,
        regions,
        overlay,
    })
}

struct Component {
    pixels: usize,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
    indices: Vec<usize>,
}

impl Component {
    fn width(&self) -> u32 {
        self.x1 - self.x0 + 1
    }

    fn height(&self) -> u32 {
        self.y1 - self.y0 + 1
    }

    fn bbox_area(&self) -> u64 {
        self.width() as u64 * self.height() as u64
    }

    fn is_line_noise(&self) -> bool {
        let width = self.width();
        let height = self.height();
        let min = width.min(height);
        let max = width.max(height);
        // Printed rules are a few thumbnail pixels thick and very elongated.
        // Text-line components are taller (typically >= 8 px at 1000 px wide).
        min <= 2 || (min <= 7 && max >= min.saturating_mul(12))
    }
}

fn collect_component(
    mask: &[bool],
    visited: &mut [bool],
    start: usize,
    width: u32,
    height: u32,
) -> Component {
    let mut stack = vec![start];
    visited[start] = true;
    let mut pixels = 0usize;
    let mut x0 = width;
    let mut y0 = height;
    let mut x1 = 0u32;
    let mut y1 = 0u32;
    let mut indices = Vec::new();
    while let Some(index) = stack.pop() {
        let x = index as u32 % width;
        let y = index as u32 / width;
        pixels += 1;
        indices.push(index);
        x0 = x0.min(x);
        y0 = y0.min(y);
        x1 = x1.max(x);
        y1 = y1.max(y);
        for dy in -1i32..=1 {
            for dx in -1i32..=1 {
                if dx == 0 && dy == 0 {
                    continue;
                }
                let nx = x as i32 + dx;
                let ny = y as i32 + dy;
                if nx < 0 || ny < 0 || nx >= width as i32 || ny >= height as i32 {
                    continue;
                }
                let next = ny as usize * width as usize + nx as usize;
                if mask[next] && !visited[next] {
                    visited[next] = true;
                    stack.push(next);
                }
            }
        }
    }
    Component {
        pixels,
        x0,
        y0,
        x1,
        y1,
        indices,
    }
}

fn thumbnail_size(width: u32, height: u32) -> (u32, u32) {
    let long = width.max(height);
    if long <= MAX_THUMBNAIL_SIDE {
        return (width.max(1), height.max(1));
    }
    let factor = MAX_THUMBNAIL_SIDE as f64 / long as f64;
    (
        ((width as f64 * factor).round() as u32).max(1),
        ((height as f64 * factor).round() as u32).max(1),
    )
}

#[allow(clippy::too_many_arguments)]
fn fill_scaled_bbox(
    mask: &mut [bool],
    thumb_width: u32,
    thumb_height: u32,
    page_width: u32,
    page_height: u32,
    bbox: [u32; 4],
    padding: u32,
) {
    let x0 = scale_coord(bbox[0], page_width, thumb_width).saturating_sub(padding);
    let y0 = scale_coord(bbox[1], page_height, thumb_height).saturating_sub(padding);
    let x1 = (scale_coord(bbox[2], page_width, thumb_width) + padding).min(thumb_width);
    let y1 = (scale_coord(bbox[3], page_height, thumb_height) + padding).min(thumb_height);
    for y in y0..y1 {
        for x in x0..x1 {
            mask[y as usize * thumb_width as usize + x as usize] = true;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_scaled_rect(
    image: &mut RgbImage,
    thumb_width: u32,
    thumb_height: u32,
    page_width: u32,
    page_height: u32,
    bbox: [u32; 4],
    color: Rgb<u8>,
) {
    let x0 = scale_coord(bbox[0], page_width, thumb_width);
    let y0 = scale_coord(bbox[1], page_height, thumb_height);
    let x1 = scale_coord(bbox[2], page_width, thumb_width);
    let y1 = scale_coord(bbox[3], page_height, thumb_height);
    draw_rect(image, [x0 as i32, y0 as i32, x1 as i32, y1 as i32], color);
}

fn draw_rect(image: &mut RgbImage, bbox: [i32; 4], color: Rgb<u8>) {
    let width = image.width() as i32;
    let height = image.height() as i32;
    let x0 = bbox[0].clamp(0, width - 1);
    let y0 = bbox[1].clamp(0, height - 1);
    let x1 = bbox[2].clamp(0, width - 1);
    let y1 = bbox[3].clamp(0, height - 1);
    for x in x0..=x1 {
        image.put_pixel(x as u32, y0 as u32, color);
        image.put_pixel(x as u32, y1 as u32, color);
    }
    for y in y0..=y1 {
        image.put_pixel(x0 as u32, y as u32, color);
        image.put_pixel(x1 as u32, y as u32, color);
    }
}

fn scale_coord(value: u32, from: u32, to: u32) -> u32 {
    if from == 0 {
        return 0;
    }
    ((value as f64 * to as f64 / from as f64).round() as u32).min(to)
}

fn bbox_area(bbox: [u32; 4]) -> f64 {
    let width = bbox[2].saturating_sub(bbox[0]);
    let height = bbox[3].saturating_sub(bbox[1]);
    width as f64 * height as f64
}

fn is_text_like(label: &str) -> bool {
    !(label.eq_ignore_ascii_case("image")
        || label.eq_ignore_ascii_case("figure")
        || label.eq_ignore_ascii_case("diagram")
        || label.eq_ignore_ascii_case("table")
        || label.eq_ignore_ascii_case("blank-page"))
}

fn is_placeholder(value: &str) -> bool {
    matches!(
        value.to_lowercase().as_str(),
        "" | "—" | "-" | "–" | "x" | "х" | "--"
    )
}

/// Estimate how many visual rows the printed table has by counting long
/// horizontal rules inside its bbox. Returns `None` when the crop is too small
/// or the line signal is too weak.
fn expected_table_rows(
    image: &RgbImage,
    bbox: [u32; 4],
    page_width: u32,
    page_height: u32,
) -> Option<usize> {
    let crop = crop_scaled(image, bbox, page_width, page_height)?;
    if crop.width() < 40 || crop.height() < 30 {
        return None;
    }
    let mut histogram = [0u64; 256];
    let mut gray = vec![0u8; (crop.width() * crop.height()) as usize];
    for (index, pixel) in crop.pixels().enumerate() {
        let value =
            ((pixel[0] as u32 * 299 + pixel[1] as u32 * 587 + pixel[2] as u32 * 114) / 1000) as u8;
        gray[index] = value;
        histogram[value as usize] += 1;
    }
    let threshold = otsu_threshold(&histogram);
    let width = crop.width();
    let height = crop.height();
    let mut candidates = vec![false; height as usize];
    for y in 0..height {
        let ink_pixels = (0..width)
            .filter(|x| gray[(y * width + x) as usize] < threshold)
            .count();
        if ink_pixels as f64 >= width as f64 * 0.30 {
            candidates[y as usize] = true;
        }
    }
    // Printed table rules are thin (1-4 px). A text line inside a cell is a
    // taller contiguous ink band; ignoring those avoids counting wrapped text
    // as extra table rows.
    let mut bands = 0usize;
    let mut group_start: Option<usize> = None;
    for y in 0..=height as usize {
        let active = y < height as usize && candidates[y];
        match (active, group_start) {
            (true, None) => group_start = Some(y),
            (false, Some(start)) => {
                let thickness = y.saturating_sub(start);
                if thickness <= 4 {
                    bands += 1;
                }
                group_start = None;
            }
            _ => {}
        }
    }
    if bands < 3 {
        return None;
    }
    Some(bands.saturating_sub(1))
}

fn crop_scaled(
    image: &RgbImage,
    bbox: [u32; 4],
    page_width: u32,
    page_height: u32,
) -> Option<RgbImage> {
    if page_width == 0 || page_height == 0 {
        return None;
    }
    let x0 = (bbox[0] as f64 * image.width() as f64 / page_width as f64).round() as u32;
    let y0 = (bbox[1] as f64 * image.height() as f64 / page_height as f64).round() as u32;
    let x1 = (bbox[2] as f64 * image.width() as f64 / page_width as f64).round() as u32;
    let y1 = (bbox[3] as f64 * image.height() as f64 / page_height as f64).round() as u32;
    let x0 = x0.min(image.width());
    let y0 = y0.min(image.height());
    let x1 = x1.min(image.width());
    let y1 = y1.min(image.height());
    if x1.saturating_sub(x0) < 8 || y1.saturating_sub(y0) < 8 {
        return None;
    }
    Some(image::imageops::crop_imm(image, x0, y0, x1 - x0, y1 - y0).to_image())
}

fn first_text(grid: &TableGrid, row: usize) -> String {
    grid.rows
        .get(row)
        .map(|cells| {
            cells
                .iter()
                .flatten()
                .map(|cell| cell.text.trim())
                .find(|text| !text.is_empty())
                .unwrap_or("")
                .to_string()
        })
        .unwrap_or_default()
}

/// File paths returned by completeness are absolute for `_meta.json`; the
/// quality report stores only the relative file name.
pub fn coverage_output_paths(outcome: &CompletenessOutcome) -> Vec<PathBuf> {
    outcome.files.iter().map(PathBuf::from).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::jpeg::JpegEncoder;
    use ocr_core::{CompletenessReport, DetailReport, QualityReport};

    fn page(blocks: Vec<LayoutBlock>) -> PageQualityInput {
        PageQualityInput {
            page_number: 1,
            source_index: 0,
            rotation: ocr_core::Rotation::None,
            finish_reason: None,
            width: 400,
            height: 400,
            blocks,
        }
    }

    fn block(label: &str, bbox: [u32; 4], text: &str) -> LayoutBlock {
        LayoutBlock {
            bbox,
            label: label.to_string(),
            content: format!("<p>{text}</p>"),
            text: text.to_string(),
        }
    }

    fn jpeg_with_rects(rects: &[[u32; 4]]) -> Vec<u8> {
        let mut image = RgbImage::from_pixel(400, 400, Rgb([255, 255, 255]));
        for rect in rects {
            for y in rect[1]..rect[3] {
                for x in rect[0]..rect[2] {
                    image.put_pixel(x, y, Rgb([0, 0, 0]));
                }
            }
        }
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, 100)
            .encode_image(&image)
            .unwrap();
        jpeg
    }

    fn empty_report() -> QualityReport {
        QualityReport::new("scan.jpg", "now", DetailReport::default())
    }

    #[test]
    fn uncovered_rectangle_warns_and_overlay_has_red_pixels() {
        let jpeg = jpeg_with_rects(&[[20, 20, 200, 200], [300, 300, 360, 360]]);
        let page = page(vec![block("Text", [10, 10, 210, 210], "inside")]);
        let tmp = tempfile::tempdir().unwrap();
        let settings = QualitySettings::default();
        let outcome = analyze_completeness(
            &[page],
            &[&jpeg],
            &empty_report(),
            &settings,
            tmp.path(),
            "scan",
        )
        .unwrap();
        let completion = &outcome.report.pages[0];
        assert!(!completion.uncovered_regions.is_empty());
        let region = &completion.uncovered_regions[0];
        assert!(
            region.bbox[0] >= 240 && region.bbox[1] >= 240,
            "{:?}",
            region.bbox
        );
        assert!(completion.covered_ink_fraction < 0.95);
        assert_eq!(outcome.report.status, QualityStatus::Warn);
        let png = tmp.path().join("scan_quality_cover_p1.png");
        assert!(png.is_file());
        let overlay = image::open(&png).unwrap().to_rgb8();
        assert!(overlay
            .pixels()
            .any(|pixel| pixel[0] > 180 && pixel[1] < 80 && pixel[2] < 80));
    }

    #[test]
    fn fully_covered_page_passes() {
        let jpeg = jpeg_with_rects(&[[40, 40, 120, 120]]);
        let page = page(vec![block(
            "Text",
            [0, 0, 400, 400],
            "all covered text is long enough for model health",
        )]);
        let tmp = tempfile::tempdir().unwrap();
        let outcome = analyze_completeness(
            &[page],
            &[&jpeg],
            &empty_report(),
            &QualitySettings::default(),
            tmp.path(),
            "scan",
        )
        .unwrap();
        assert!(outcome.report.pages[0].uncovered_regions.is_empty());
        assert!(outcome.report.pages[0].covered_ink_fraction >= 0.99);
        assert_eq!(outcome.report.status, QualityStatus::Pass);
    }

    #[test]
    fn blank_page_has_no_coverage_warning() {
        let jpeg = jpeg_with_rects(&[]);
        let page = page(Vec::new());
        let tmp = tempfile::tempdir().unwrap();
        let outcome = analyze_completeness(
            &[page],
            &[&jpeg],
            &empty_report(),
            &QualitySettings::default(),
            tmp.path(),
            "scan",
        )
        .unwrap();
        assert!(outcome.report.pages[0].uncovered_regions.is_empty());
        assert_eq!(outcome.report.pages[0].covered_ink_fraction, 1.0);
        assert_eq!(outcome.report.status, QualityStatus::Pass);
    }

    #[test]
    fn large_empty_text_block_reports_density() {
        let jpeg = jpeg_with_rects(&[]);
        let page = page(vec![
            block("Text", [10, 10, 390, 100], "some regular text here"),
            block("Text", [10, 120, 390, 300], ""),
        ]);
        let tmp = tempfile::tempdir().unwrap();
        let outcome = analyze_completeness(
            &[page],
            &[&jpeg],
            &empty_report(),
            &QualitySettings::default(),
            tmp.path(),
            "scan",
        )
        .unwrap();
        assert!(!outcome.report.pages[0].text_density_warnings.is_empty());
    }

    #[test]
    fn empty_numeric_table_cell_warns() {
        let html = r#"<table>
          <thead><tr><th>Количество</th><th>Цена</th><th>Стоимость без налога</th></tr></thead>
          <tbody><tr><td>1</td><td></td><td>100.00</td></tr>
          <tr><td colspan="2">Всего</td><td>100.00</td></tr></tbody>
        </table>"#;
        let table = LayoutBlock {
            bbox: [0, 0, 400, 200],
            label: "Table".to_string(),
            content: html.to_string(),
            text: ocr_core::html_to_text(html),
        };
        let page = page(vec![table]);
        let tmp = tempfile::tempdir().unwrap();
        let outcome = analyze_completeness(
            &[page],
            &[&jpeg_with_rects(&[])],
            &empty_report(),
            &QualitySettings::default(),
            tmp.path(),
            "scan",
        )
        .unwrap();
        assert!(outcome.report.pages[0]
            .table_issues
            .iter()
            .any(|issue| issue.contains("empty numeric cell")));
    }

    fn table_image(line_ys: &[u32]) -> Vec<u8> {
        let mut image = RgbImage::from_pixel(400, 400, Rgb([255, 255, 255]));
        for y in line_ys {
            for x in 10..390 {
                image.put_pixel(x, *y, Rgb([0, 0, 0]));
            }
        }
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, 100)
            .encode_image(&image)
            .unwrap();
        jpeg
    }

    fn simple_table(rows: usize) -> LayoutBlock {
        let mut html = String::from(
            "<table><tr><th>Количество</th><th>Цена</th><th>Стоимость без налога</th></tr>",
        );
        for _ in 0..rows {
            html.push_str("<tr><td>1</td><td>100.00</td><td>100.00</td></tr>");
        }
        html.push_str("</table>");
        LayoutBlock {
            bbox: [0, 0, 400, 400],
            label: "Table".to_string(),
            content: html.clone(),
            text: ocr_core::html_to_text(&html),
        }
    }

    #[test]
    fn too_many_horizontal_bands_warn_about_missing_rows() {
        let line_ys: Vec<u32> = (0..16).map(|index| 20 + index * 22).collect();
        let page = page(vec![simple_table(12)]);
        let tmp = tempfile::tempdir().unwrap();
        let outcome = analyze_completeness(
            &[page],
            &[&table_image(&line_ys)],
            &empty_report(),
            &QualitySettings::default(),
            tmp.path(),
            "scan",
        )
        .unwrap();
        assert!(outcome.report.pages[0]
            .table_issues
            .iter()
            .any(|issue| issue.contains("possible missing table rows")));
    }

    #[test]
    fn normal_and_merged_tables_do_not_warn_about_rows() {
        let normal: Vec<u32> = (0..14).map(|index| 20 + index * 27).collect();
        let merged: Vec<u32> = (0..12).map(|index| 20 + index * 32).collect();
        for lines in [&normal[..], &merged[..]] {
            let rows = 12;
            let page = page(vec![simple_table(rows)]);
            let tmp = tempfile::tempdir().unwrap();
            let outcome = analyze_completeness(
                &[page],
                &[&table_image(lines)],
                &empty_report(),
                &QualitySettings::default(),
                tmp.path(),
                "scan",
            )
            .unwrap();
            assert!(
                !outcome.report.pages[0]
                    .table_issues
                    .iter()
                    .any(|issue| issue.contains("possible missing table rows")),
                "{:?}",
                outcome.report.pages[0].table_issues
            );
        }
    }

    #[test]
    fn table_without_header_or_totals_is_reported() {
        let html = r#"<table><tr><td>1</td><td>2</td></tr><tr><td>3</td><td>4</td></tr></table>"#;
        let table = LayoutBlock {
            bbox: [0, 0, 400, 200],
            label: "Table".to_string(),
            content: html.to_string(),
            text: ocr_core::html_to_text(html),
        };
        let tmp = tempfile::tempdir().unwrap();
        let outcome = analyze_completeness(
            &[page(vec![table])],
            &[&jpeg_with_rects(&[])],
            &empty_report(),
            &QualitySettings::default(),
            tmp.path(),
            "scan",
        )
        .unwrap();
        let issues = &outcome.report.pages[0].table_issues;
        assert!(issues.iter().any(|issue| issue.contains("no header")));
        assert!(issues.iter().any(|issue| issue.contains("no totals")));
    }

    #[test]
    fn model_health_flags_length_and_repetition() {
        let mut page = page(vec![block("Text", [0, 0, 400, 400], "same line")]);
        page.finish_reason = Some("length".to_string());
        page.blocks = (0..20)
            .map(|_| {
                let mut truncated =
                    block("Text", [0, 0, 400, 400], "same line repeated many times");
                truncated.content = "<p>same line repeated many times".to_string();
                truncated
            })
            .collect();
        let tmp = tempfile::tempdir().unwrap();
        let outcome = analyze_completeness(
            &[page],
            &[&jpeg_with_rects(&[[40, 40, 120, 120]])],
            &empty_report(),
            &QualitySettings::default(),
            tmp.path(),
            "scan",
        )
        .unwrap();
        let health = &outcome.report.pages[0].model_health;
        assert!(health
            .iter()
            .any(|item| item.contains("finish_reason=length")));
        assert!(health.iter().any(|item| item.contains("repetition")));
    }

    #[test]
    fn completeness_off_keeps_the_report_unchanged() {
        let page = page(Vec::new());
        let settings = QualitySettings {
            completeness: false,
            ..QualitySettings::default()
        };
        let report = empty_report();
        let before = serde_json::to_value(&report).unwrap();
        let outcome = analyze_completeness(
            &[page],
            &[&jpeg_with_rects(&[])],
            &report,
            &settings,
            std::path::Path::new("."),
            "scan",
        )
        .unwrap();
        assert!(outcome.report.pages.is_empty());
        assert!(outcome.files.is_empty());
        let after = serde_json::to_value(&report).unwrap();
        assert_eq!(after, before);
        assert!(after.get("completeness").is_none());
    }

    #[test]
    fn blank_page_with_ink_fails_and_no_layout_is_reported() {
        let blank = page(Vec::new());
        let tmp = tempfile::tempdir().unwrap();
        let outcome = analyze_completeness(
            &[blank],
            &[&jpeg_with_rects(&[[40, 40, 120, 120]])],
            &empty_report(),
            &QualitySettings::default(),
            tmp.path(),
            "scan",
        )
        .unwrap();
        assert_eq!(outcome.report.status, QualityStatus::Fail);
        assert!(outcome.report.pages[0]
            .model_health
            .iter()
            .any(|item| item.contains("blank model page")));

        let mut no_layout = page(vec![block(
            "block",
            [0, 0, 400, 400],
            "a long enough fallback text to avoid the short-text rule",
        )]);
        no_layout.width = 400;
        let outcome = analyze_completeness(
            &[no_layout],
            &[&jpeg_with_rects(&[[40, 40, 120, 120]])],
            &empty_report(),
            &QualitySettings::default(),
            tmp.path(),
            "scan",
        )
        .unwrap();
        assert!(outcome.report.pages[0]
            .model_health
            .iter()
            .any(|item| item.contains("ignored layout")));
    }

    #[test]
    fn coverage_image_can_be_disabled_without_losing_metrics() {
        let page = page(vec![block("Text", [0, 0, 400, 400], "covered text")]);
        let settings = QualitySettings {
            coverage_image: false,
            ..QualitySettings::default()
        };
        let tmp = tempfile::tempdir().unwrap();
        let outcome = analyze_completeness(
            &[page],
            &[&jpeg_with_rects(&[[40, 40, 120, 120]])],
            &empty_report(),
            &settings,
            tmp.path(),
            "scan",
        )
        .unwrap();
        assert!(outcome.files.is_empty());
        assert!(outcome.report.pages[0].coverage_image.is_none());
        assert!(outcome.report.pages[0].covered_ink_fraction > 0.0);
    }

    #[test]
    fn completeness_does_not_touch_the_ocr_request_counter() {
        let mut report = empty_report();
        report.detail_pass.requests = 3;
        let page = page(Vec::new());
        let tmp = tempfile::tempdir().unwrap();
        analyze_completeness(
            &[page],
            &[&jpeg_with_rects(&[])],
            &report,
            &QualitySettings::default(),
            tmp.path(),
            "scan",
        )
        .unwrap();
        assert_eq!(report.detail_pass.requests, 3);
    }

    #[test]
    fn quality_serialization_includes_completeness_status() {
        let mut report = empty_report();
        report.completeness = Some(CompletenessReport {
            status: QualityStatus::Warn,
            pages: Vec::new(),
            reasons: vec!["coverage 97.3%".to_string()],
        });
        let value = serde_json::to_value(&report).unwrap();
        assert_eq!(value["completeness"]["status"], "warn");
        assert_eq!(value["status"], "warn");
    }
}
