//! Coverage-driven second OCR attempt.
//!
//! When the completeness probe finds a page with an actionable issue, render
//! that page once more at a higher resolution, recognize it, and keep the result
//! only when it is measurably better. The same page budget and cancellation
//! semantics as the detail pass apply.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use image::codecs::jpeg::JpegEncoder;
use image::RgbImage;
use ocr_core::{
    analyze_table, clean_model_html, detect_table_columns, extract_fields, html_table_grid,
    html_to_text, map_bbox_to_image, normalize_cell_text, parse_layout_blocks, parse_money_kopecks,
    CheckStatus, CompletenessPage, CoveragePass, CoveragePassPage, CoveragePassReport, FieldKind,
    LayoutBlock, LogLevel, QualityReport, QualityStatus, TableCell, TableColumns, TableGrid,
    TargetedTableReport,
};
use ocr_engine::OcrServer;
use ocr_pdf::{PdfRenderer, RenderOptions};

use crate::completeness::analyze_coverage;
use crate::quality::PageQualityInput;

/// At most this many pages are retried per document.
pub const MAX_RETRIES_PER_DOC: usize = 3;
/// Retry resolution multiplier over the base DPI.
const RETRY_MULTIPLIER: u32 = 2;
/// Targeted table crops use 3x base DPI, capped like the page retry.
const TARGETED_MULTIPLIER: u32 = 3;
/// Hard cap for the retry DPI.
const MAX_RETRY_DPI: u32 = 600;
/// JPEG quality matches the first pass.
const PAGE_JPEG_QUALITY: u8 = 90;
/// Crops use a slightly higher quality.
const CROP_JPEG_QUALITY: u8 = 93;
/// Lowest coverage that auto still treats as acceptable.
const LOW_COVERAGE: f64 = 0.85;
/// Maximum OCR requests for one targeted table.
pub const MAX_TARGETED_REQUESTS: usize = 3;
/// Horizontal overlap between targeted row bands.
const BAND_OVERLAP: f64 = 0.10;
/// Padding around the table bbox before cropping.
const CROP_PADDING: f64 = 0.03;
/// Extra area below the table for a totals-only crop (the printed total is
/// often just outside the model's table bbox).
const TOTALS_BELOW: f64 = 0.15;
/// Minimum crop edge.
const MIN_CROP_SIDE: u32 = 8;

/// First-pass content for one page, kept when the retry is not better.
#[derive(Debug, Clone)]
pub struct PageReplacement {
    pub source_index: usize,
    pub page_number: Option<u32>,
    pub rotation: ocr_core::Rotation,
    pub finish_reason: Option<String>,
    pub html: String,
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// One Table block whose grid was improved by a targeted crop.
#[derive(Debug, Clone)]
pub struct TargetedTable {
    pub source_index: usize,
    pub page_number: u32,
    pub block_index: usize,
    pub html: String,
}

#[derive(Debug, Clone)]
pub struct CoverageOutcome {
    pub report: CoveragePassReport,
    pub replacements: Vec<PageReplacement>,
    pub targeted: Vec<TargetedTable>,
}

/// Metrics used to compare the first pass and the retry of one page.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PageMetrics {
    pub coverage: f64,
    pub rows: usize,
    pub totals: bool,
    pub fields: BTreeSet<FieldKind>,
    pub text_chars: usize,
}

impl PageMetrics {
    pub(crate) fn from_page(
        coverage: f64,
        blocks: &[LayoutBlock],
        fields: BTreeSet<FieldKind>,
    ) -> Self {
        let (rows, totals) = table_shape(blocks);
        let text_chars = blocks
            .iter()
            .map(|block| block.text.trim().chars().count())
            .sum();
        Self {
            coverage,
            rows,
            totals,
            fields,
            text_chars,
        }
    }
}

fn field_set(blocks: &[LayoutBlock]) -> BTreeSet<FieldKind> {
    extract_fields(blocks).into_keys().collect()
}

/// Sum of parsed rows over recognizable financial tables and whether any of
/// them has a printed totals row.
fn table_shape(blocks: &[LayoutBlock]) -> (usize, bool) {
    let mut rows = 0usize;
    let mut totals = false;
    for block in blocks {
        if !block.label.eq_ignore_ascii_case("table") {
            continue;
        }
        let Some(grid) = html_table_grid(&block.content) else {
            continue;
        };
        if !is_financial(&grid) {
            continue;
        }
        rows += grid.height();
        if has_totals_row(&grid) {
            totals = true;
        }
    }
    (rows, totals)
}

fn is_financial(grid: &TableGrid) -> bool {
    if detect_table_columns(grid).is_some() {
        return true;
    }
    let mut header = String::new();
    for row in grid.rows.iter().take(2) {
        for cell in row.iter().flatten() {
            header.push_str(&cell.text.to_lowercase());
            header.push(' ');
        }
    }
    [
        "цена",
        "стоимость",
        "сумма",
        "количество",
        "кол-во",
        "тариф",
    ]
    .iter()
    .any(|needle| header.contains(needle))
        && grid.height() >= 3
}

fn has_totals_row(grid: &TableGrid) -> bool {
    (0..grid.height()).any(|row| {
        let text = grid
            .rows
            .get(row)
            .map(|cells| {
                cells
                    .iter()
                    .flatten()
                    .map(|cell| cell.text.trim())
                    .find(|text| !text.is_empty())
                    .unwrap_or("")
                    .to_lowercase()
            })
            .unwrap_or_default();
        text.contains("всего") || text.contains("итого") || text.contains("к оплате")
    })
}

/// Whether a retried page is measurably better than the first pass.
pub(crate) fn retry_is_better(
    old: &PageMetrics,
    new: &PageMetrics,
    missing_fields: &BTreeSet<FieldKind>,
) -> bool {
    if new.text_chars < old.text_chars.saturating_mul(85) / 100 {
        return false;
    }
    if new.coverage + 0.01 < old.coverage {
        return false;
    }
    let recovered = new
        .fields
        .iter()
        .any(|kind| missing_fields.contains(kind) && !old.fields.contains(kind));
    let rows_gained = new.rows > old.rows + 1;
    let totals_gained = !old.totals && new.totals;
    let coverage_gained = new.coverage >= old.coverage + 0.03;
    recovered || rows_gained || totals_gained || coverage_gained
}

/// Trigger reason for one page, or `None` when auto has nothing actionable.
pub(crate) fn page_trigger(
    page: &PageQualityInput,
    completeness: Option<&CompletenessPage>,
    report: &QualityReport,
    mode: CoveragePass,
) -> Option<String> {
    if mode == CoveragePass::Off {
        return None;
    }
    if mode == CoveragePass::Always {
        return Some("coverage pass mode always".to_string());
    }
    let Some(completeness) = completeness else {
        return None;
    };
    let mut reasons = Vec::new();
    if completeness.status() == QualityStatus::Fail {
        reasons.push("completeness fail".to_string());
    }
    if completeness.ink_fraction > 0.0 && completeness.covered_ink_fraction < LOW_COVERAGE {
        reasons.push(format!(
            "coverage {:.1}%",
            completeness.covered_ink_fraction * 100.0
        ));
    }
    for issue in &completeness.table_issues {
        if issue.contains("possible missing table rows") {
            reasons.push("table missing rows".to_string());
        } else if issue.contains("no totals row") && issue_triggers_totals(page, issue) {
            reasons.push("table totals missing".to_string());
        }
    }
    if page.page_number == 1 && missing_header_fields(report, page) {
        reasons.push("missing header fields".to_string());
    }
    reasons.sort();
    reasons.dedup();
    if reasons.is_empty() {
        None
    } else {
        Some(reasons.join("; "))
    }
}

fn issue_triggers_totals(page: &PageQualityInput, issue: &str) -> bool {
    let Some(id) = issue.split(':').next() else {
        return false;
    };
    let Some(block_index) = id
        .strip_prefix(&format!("p{}-", page.page_number))
        .and_then(|index| index.parse::<usize>().ok())
        .and_then(|index| index.checked_sub(1))
    else {
        return false;
    };
    let Some(block) = page.blocks.get(block_index) else {
        return false;
    };
    let Some(grid) = html_table_grid(&block.content) else {
        return false;
    };
    // Short form/signature tables and continuations have no totals by design.
    // Only a self-contained financial table with real data rows is actionable.
    grid.height() >= 5 && is_financial(&grid)
}

/// Missing fields a higher-resolution retry could recover. Limited to invoice /
/// UPD headers so acts without a printed seller INN do not trigger.
fn missing_header_fields(report: &QualityReport, page: &PageQualityInput) -> bool {
    let text: String = page
        .blocks
        .iter()
        .map(|block| block.text.to_lowercase())
        .collect::<Vec<_>>()
        .join(" ");
    let invoice_like = text.contains("счет-фактура")
        || text.contains("счёт-фактура")
        || text.contains("упд")
        || text.contains("универсальный передаточный документ");
    if !invoice_like {
        return false;
    }
    let has = |kind: FieldKind| report.fields.contains_key(kind.as_str());
    (has(FieldKind::SellerInn) && !has(FieldKind::BuyerInn))
        || !has(FieldKind::InvoiceNumber)
        || !has(FieldKind::InvoiceDate)
}

/// Run the coverage pass on pages that auto (or always) selected. Rendering and
/// request failures become warnings; a cancelled job stops the pass and keeps
/// the first-pass content.
#[allow(clippy::too_many_arguments)]
pub fn run_coverage_pass(
    file: &Path,
    is_pdf: bool,
    password: Option<&str>,
    renderer: Option<&PdfRenderer>,
    server: &OcrServer,
    pages: &[PageQualityInput],
    completeness: &[CompletenessPage],
    report: &QualityReport,
    settings: &ocr_core::QualitySettings,
    base_dpi: u32,
    max_pixels: u64,
    max_tokens: u32,
    cancel: &AtomicBool,
    log: &mut dyn FnMut(LogLevel, String),
) -> CoverageOutcome {
    let started = Instant::now();
    let mut coverage = CoveragePassReport {
        enabled: settings.coverage_pass.enabled() && settings.completeness,
        mode: settings.coverage_pass.as_str().to_string(),
        ..CoveragePassReport::default()
    };
    let mut replacements = Vec::new();
    let mut targeted = Vec::new();
    if !settings.completeness {
        coverage
            .skipped
            .push("completeness is off; no coverage trigger".to_string());
        coverage.elapsed_ms = started.elapsed().as_millis() as u64;
        return CoverageOutcome {
            report: coverage,
            replacements,
            targeted,
        };
    }
    if !settings.coverage_pass.enabled() {
        coverage.skipped.push("coverage pass is off".to_string());
        coverage.elapsed_ms = started.elapsed().as_millis() as u64;
        return CoverageOutcome {
            report: coverage,
            replacements,
            targeted,
        };
    }

    let missing_fields = missing_document_fields(report);
    let triggered: Vec<(usize, String)> = pages
        .iter()
        .enumerate()
        .filter_map(|(index, page)| {
            let completeness = completeness
                .iter()
                .find(|entry| entry.page == page.page_number);
            page_trigger(page, completeness, report, settings.coverage_pass)
                .map(|reason| (index, reason))
        })
        .collect();
    if triggered.is_empty() {
        coverage
            .skipped
            .push("no actionable page issues".to_string());
        coverage.elapsed_ms = started.elapsed().as_millis() as u64;
        return CoverageOutcome {
            report: coverage,
            replacements,
            targeted,
        };
    }
    if !is_pdf {
        coverage
            .skipped
            .push("image inputs have no higher-resolution source".to_string());
        coverage.elapsed_ms = started.elapsed().as_millis() as u64;
        return CoverageOutcome {
            report: coverage,
            replacements,
            targeted,
        };
    }
    let Some(renderer) = renderer else {
        coverage
            .warnings
            .push("PDF renderer is not initialized; retry skipped".to_string());
        coverage.elapsed_ms = started.elapsed().as_millis() as u64;
        return CoverageOutcome {
            report: coverage,
            replacements,
            targeted,
        };
    };

    for (index, reason) in triggered.into_iter().take(MAX_RETRIES_PER_DOC) {
        if cancel.load(Ordering::Relaxed) {
            coverage.skipped.push("cancelled".to_string());
            break;
        }
        let page = &pages[index];
        let old_coverage = completeness
            .iter()
            .find(|entry| entry.page == page.page_number)
            .map(|entry| entry.covered_ink_fraction)
            .unwrap_or(1.0);
        let old_metrics =
            PageMetrics::from_page(old_coverage, &page.blocks, field_set(&page.blocks));
        let target_dpi = base_dpi
            .saturating_mul(RETRY_MULTIPLIER)
            .min(MAX_RETRY_DPI)
            .max(1);
        if target_dpi <= base_dpi {
            coverage.warnings.push(format!(
                "page {}: retry DPI is capped at the base DPI",
                page.page_number
            ));
            continue;
        }
        log(
            LogLevel::Info,
            format!(
                "coverage pass: page {}: retry at {} dpi ({reason})",
                page.page_number, target_dpi
            ),
        );
        let options = RenderOptions {
            dpi: target_dpi,
            max_pixels,
            password: password.map(str::to_string),
            rotation: page.rotation,
        };
        let (image, _) = match renderer.render_page_image(file, page.source_index, &options) {
            Ok(rendered) => rendered,
            Err(error) => {
                coverage.warnings.push(format!(
                    "page {}: cannot render retry: {error:#}",
                    page.page_number
                ));
                continue;
            }
        };
        if image.width() <= page.width && image.height() <= page.height {
            coverage.warnings.push(format!(
                "page {}: retry has no more pixels than the first pass",
                page.page_number
            ));
            continue;
        }
        let width = image.width();
        let height = image.height();
        let mut retry_jpeg = Vec::new();
        if let Err(error) =
            JpegEncoder::new_with_quality(&mut retry_jpeg, PAGE_JPEG_QUALITY).encode_image(&image)
        {
            coverage.warnings.push(format!(
                "page {}: cannot encode retry JPEG: {error:#}",
                page.page_number
            ));
            continue;
        }
        let answer = match recognize_cancellable(server, &retry_jpeg, max_tokens, cancel) {
            Ok(answer) => answer,
            Err(error) => {
                if cancel.load(Ordering::Relaxed) {
                    coverage.skipped.push("cancelled".to_string());
                    break;
                }
                coverage.warnings.push(format!(
                    "page {}: retry request failed: {error:#}",
                    page.page_number
                ));
                continue;
            }
        };
        coverage.requests += 1;
        let html = clean_model_html(&answer.text);
        let blocks = parse_layout_blocks(&html, width, height);
        let new_coverage = match analyze_coverage(&retry_jpeg, width, height, &blocks) {
            Ok(metrics) => metrics.covered_ink_fraction,
            Err(error) => {
                coverage.warnings.push(format!(
                    "page {}: cannot measure retry coverage: {error:#}",
                    page.page_number
                ));
                continue;
            }
        };
        let new_metrics = PageMetrics::from_page(new_coverage, &blocks, field_set(&blocks));
        let applied =
            !blocks.is_empty() && retry_is_better(&old_metrics, &new_metrics, &missing_fields);
        let recovered_fields = new_metrics
            .fields
            .iter()
            .filter(|kind| missing_fields.contains(*kind) && !old_metrics.fields.contains(*kind))
            .map(|kind| kind.as_str().to_string())
            .collect();
        coverage.pages.push(CoveragePassPage {
            page: page.page_number,
            reason,
            old_coverage,
            new_coverage,
            old_rows: old_metrics.rows,
            new_rows: new_metrics.rows,
            old_totals: old_metrics.totals,
            new_totals: new_metrics.totals,
            applied,
            recovered_fields,
        });
        if applied {
            log(
                LogLevel::Info,
                format!(
                    "coverage pass: page {} retried, coverage {:.1}% -> {:.1}%, table rows {} -> {}",
                    page.page_number,
                    old_coverage * 100.0,
                    new_coverage * 100.0,
                    old_metrics.rows,
                    new_metrics.rows
                ),
            );
            replacements.push(PageReplacement {
                source_index: page.source_index,
                page_number: Some(page.page_number),
                rotation: page.rotation,
                finish_reason: answer.finish_reason.clone(),
                html,
                jpeg: retry_jpeg,
                width,
                height,
            });
        } else {
            log(
                LogLevel::Info,
                format!(
                    "coverage pass: page {} retry kept the first pass (coverage {:.1}% -> {:.1}%)",
                    page.page_number,
                    old_coverage * 100.0,
                    new_coverage * 100.0
                ),
            );
        }
    }
    // Targeted fallback: only after a full-page retry produced a comparable
    // result that was rejected. One table per page, at most three crop
    // requests, and only for tables named by a completeness warning.
    let rejected: BTreeSet<u32> = coverage
        .pages
        .iter()
        .filter(|page| !page.applied)
        .map(|page| page.page)
        .collect();
    for page in pages {
        if !rejected.contains(&page.page_number) || cancel.load(Ordering::Relaxed) {
            continue;
        }
        let Some(entry) = completeness
            .iter()
            .find(|entry| entry.page == page.page_number)
        else {
            continue;
        };
        let Some(target) = targeted_table_target(page, entry) else {
            continue;
        };
        match run_targeted_table(
            file, password, renderer, server, page, &target, base_dpi, max_pixels, max_tokens,
            cancel,
        ) {
            Ok(outcome) => {
                coverage.requests += outcome.report.requests;
                let applied = outcome.report.applied;
                log(
                    if applied {
                        LogLevel::Info
                    } else {
                        LogLevel::Warning
                    },
                    format!(
                        "coverage pass: page {} targeted table {}: rows {} -> {}, totals {} -> {}, {} request(s), {}",
                        page.page_number,
                        outcome.report.table,
                        outcome.report.old_rows,
                        outcome.report.new_rows,
                        if outcome.report.old_totals { "yes" } else { "no" },
                        if outcome.report.new_totals { "yes" } else { "no" },
                        outcome.report.requests,
                        if applied { "applied" } else { "kept the first table" }
                    ),
                );
                coverage.targeted.push(outcome.report);
                if let Some(table) = outcome.table {
                    targeted.push(table);
                }
            }
            Err(error) => {
                coverage.warnings.push(format!(
                    "page {}: targeted table crop failed: {error:#}",
                    page.page_number
                ));
            }
        }
    }
    coverage.elapsed_ms = started.elapsed().as_millis() as u64;
    if cancel.load(Ordering::Relaxed) && !coverage.skipped.iter().any(|line| line == "cancelled") {
        coverage.skipped.push("cancelled".to_string());
    }
    CoverageOutcome {
        report: coverage,
        replacements,
        targeted,
    }
}

/// One table selected for a targeted crop.
struct TargetedTarget {
    block_index: usize,
    id: String,
    bbox: [u32; 4],
    grid: TableGrid,
    want_rows: bool,
    want_totals: bool,
}

impl TargetedTarget {
    fn kind(&self) -> &'static str {
        match (self.want_rows, self.want_totals) {
            (true, true) => "rows+totals",
            (true, false) => "rows",
            (false, true) => "totals",
            (false, false) => "none",
        }
    }
}

struct TargetedRun {
    report: TargetedTableReport,
    table: Option<TargetedTable>,
}

fn targeted_table_target(
    page: &PageQualityInput,
    completeness: &CompletenessPage,
) -> Option<TargetedTarget> {
    let mut rows_target: Option<TargetedTarget> = None;
    let mut totals_target: Option<TargetedTarget> = None;
    for issue in &completeness.table_issues {
        let Some((id, block_index)) = issue_block(page, issue) else {
            continue;
        };
        let Some(block) = page.blocks.get(block_index) else {
            continue;
        };
        let Some(grid) = html_table_grid(&block.content) else {
            continue;
        };
        if issue.contains("possible missing table rows") && rows_target.is_none() {
            rows_target = Some(TargetedTarget {
                block_index,
                id,
                bbox: block.bbox,
                grid,
                want_rows: true,
                want_totals: false,
            });
        } else if issue.contains("no totals row")
            && grid.height() >= 5
            && is_financial(&grid)
            && totals_target.is_none()
        {
            totals_target = Some(TargetedTarget {
                block_index,
                id,
                bbox: block.bbox,
                grid,
                want_rows: false,
                want_totals: true,
            });
        }
    }
    if let Some(mut target) = rows_target {
        target.want_totals = completeness.table_issues.iter().any(|issue| {
            issue.starts_with(&format!("{}:", target.id)) && issue.contains("no totals row")
        });
        return Some(target);
    }
    totals_target
}

fn issue_block(page: &PageQualityInput, issue: &str) -> Option<(String, usize)> {
    let (id, _) = issue.split_once(':')?;
    let prefix = format!("p{}-", page.page_number);
    let index = id.strip_prefix(&prefix)?.parse::<usize>().ok()?;
    let index = index.checked_sub(1)?;
    Some((id.to_string(), index))
}

#[allow(clippy::too_many_arguments)]
fn run_targeted_table(
    file: &Path,
    password: Option<&str>,
    renderer: &PdfRenderer,
    server: &OcrServer,
    page: &PageQualityInput,
    target: &TargetedTarget,
    base_dpi: u32,
    max_pixels: u64,
    max_tokens: u32,
    cancel: &AtomicBool,
) -> Result<TargetedRun> {
    let old_rows = target.grid.height();
    let old_totals = has_totals_row(&target.grid);
    let mut report = TargetedTableReport {
        page: page.page_number,
        table: target.id.clone(),
        bbox: target.bbox,
        kind: target.kind().to_string(),
        bands: 0,
        requests: 0,
        old_rows,
        new_rows: old_rows,
        old_totals,
        new_totals: old_totals,
        applied: false,
        warnings: Vec::new(),
    };
    let target_dpi = base_dpi
        .saturating_mul(TARGETED_MULTIPLIER)
        .min(MAX_RETRY_DPI)
        .max(base_dpi + 1);
    let options = RenderOptions {
        dpi: target_dpi,
        max_pixels,
        password: password.map(str::to_string),
        rotation: page.rotation,
    };
    let (image, _) = renderer
        .render_page_image(file, page.source_index, &options)
        .with_context(|| {
            format!(
                "page {}: cannot render targeted table crop at {target_dpi} dpi",
                page.page_number
            )
        })?;
    let Some(table_rect) = image_table_rect(page, target.bbox, image.width(), image.height())
    else {
        report
            .warnings
            .push("table bbox cannot be mapped to the rendered page".to_string());
        return Ok(TargetedRun {
            report,
            table: None,
        });
    };

    let bands = if target.want_rows {
        targeted_band_count(target.grid.height())
    } else {
        1
    };
    report.bands = bands;
    let ranges: Vec<(f64, f64)> = if target.want_rows {
        band_ranges(bands)
    } else {
        vec![(0.70, 1.0)]
    };
    let mut merged = target.grid.clone();
    let mut texts = Vec::new();
    for (band_index, (start, end)) in ranges.iter().enumerate() {
        if report.requests >= MAX_TARGETED_REQUESTS as u32 {
            report
                .warnings
                .push("targeted request budget reached".to_string());
            break;
        }
        if cancel.load(Ordering::Relaxed) {
            report.warnings.push("cancelled".to_string());
            break;
        }
        let extra_below = if target.want_totals && band_index + 1 == ranges.len() {
            if target.want_rows {
                0.10
            } else {
                TOTALS_BELOW
            }
        } else {
            0.0
        };
        let rect = band_image_rect(&table_rect, *start, *end, extra_below, image.height());
        let Some(crop) = crop_rgb(&image, rect) else {
            report
                .warnings
                .push(format!("band {}: empty crop", band_index + 1));
            continue;
        };
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, CROP_JPEG_QUALITY)
            .encode_image(&crop)
            .with_context(|| format!("band {}: cannot encode JPEG", band_index + 1))?;
        report.requests += 1;
        let answer = match recognize_cancellable(server, &jpeg, max_tokens, cancel) {
            Ok(answer) => answer,
            Err(error) => {
                if cancel.load(Ordering::Relaxed) {
                    report.warnings.push("cancelled".to_string());
                    break;
                }
                report
                    .warnings
                    .push(format!("band {} request failed: {error:#}", band_index + 1));
                continue;
            }
        };
        texts.push(html_to_text(&answer.text));
        let candidates = candidate_grids(&answer.text, crop.width(), crop.height());
        let candidate = best_grid_for_width(&candidates, target.grid.width());
        let Some(candidate) = candidate else {
            continue;
        };
        if candidate.width() != target.grid.width() {
            report.warnings.push(format!(
                "band {}: grid width {} does not match base {}",
                band_index + 1,
                candidate.width(),
                target.grid.width()
            ));
            continue;
        }
        merge_candidate_rows(&mut merged, &candidate);
        if target.want_totals && !has_totals_row(&merged) {
            if let Some(row) = totals_row_of(&candidate) {
                let _ = try_add_totals_row(&mut merged, &row);
            }
        }
    }
    if target.want_totals && !has_totals_row(&merged) {
        if let Some(value) = texts.iter().find_map(|text| totals_value_from_text(text)) {
            let _ = try_add_totals_value(&mut merged, value);
        }
    }

    report.new_rows = merged.height();
    report.new_totals = has_totals_row(&merged);
    let better = report.new_rows > report.old_rows || (!report.old_totals && report.new_totals);
    let arithmetic_ok = table_checks_pass(&merged);
    report.applied = better && arithmetic_ok;
    if !arithmetic_ok {
        report
            .warnings
            .push("merged table failed arithmetic checks".to_string());
    }
    if !report.applied {
        return Ok(TargetedRun {
            report,
            table: None,
        });
    }
    Ok(TargetedRun {
        report,
        table: Some(TargetedTable {
            source_index: page.source_index,
            page_number: page.page_number,
            block_index: target.block_index,
            html: merged.to_html(),
        }),
    })
}

fn targeted_band_count(grid_height: usize) -> usize {
    if grid_height >= 8 {
        3
    } else {
        2
    }
}

/// Equal horizontal bands with ~10% overlap between neighbours.
fn band_ranges(bands: usize) -> Vec<(f64, f64)> {
    let bands = bands.clamp(1, MAX_TARGETED_REQUESTS);
    if bands == 1 {
        return vec![(0.0, 1.0)];
    }
    let width = 1.0 / bands as f64;
    let half_overlap = BAND_OVERLAP / 2.0;
    (0..bands)
        .map(|index| {
            let start = (index as f64 * width - half_overlap).max(0.0);
            let end = ((index + 1) as f64 * width + half_overlap).min(1.0);
            (start, end)
        })
        .collect()
}

fn image_table_rect(
    page: &PageQualityInput,
    bbox: [u32; 4],
    image_width: u32,
    image_height: u32,
) -> Option<[u32; 4]> {
    let width = bbox[2].saturating_sub(bbox[0]) as f64;
    let height = bbox[3].saturating_sub(bbox[1]) as f64;
    let pad_x = (width * CROP_PADDING).max(4.0);
    let pad_y = (height * CROP_PADDING).max(4.0);
    let padded = [
        (bbox[0] as f64 - pad_x).max(0.0) as u32,
        (bbox[1] as f64 - pad_y).max(0.0) as u32,
        ((bbox[2] as f64 + pad_x).min(page.width as f64)) as u32,
        ((bbox[3] as f64 + pad_y).min(page.height as f64)) as u32,
    ];
    map_bbox_to_image(padded, page.width, page.height, image_width, image_height)
}

fn band_image_rect(
    table: &[u32; 4],
    start: f64,
    end: f64,
    extra_below: f64,
    image_height: u32,
) -> [u32; 4] {
    let height = table[3].saturating_sub(table[1]) as f64;
    let y0 = table[1] as f64 + height * start;
    let y1 = table[1] as f64 + height * end + height * extra_below;
    [
        table[0],
        y0.round().max(0.0) as u32,
        table[2],
        y1.round().min(image_height as f64) as u32,
    ]
}

fn crop_rgb(image: &RgbImage, bbox: [u32; 4]) -> Option<RgbImage> {
    let width = image.width();
    let height = image.height();
    let x0 = bbox[0].min(width);
    let y0 = bbox[1].min(height);
    let x1 = bbox[2].min(width);
    let y1 = bbox[3].min(height);
    if x1.saturating_sub(x0) < MIN_CROP_SIDE || y1.saturating_sub(y0) < MIN_CROP_SIDE {
        return None;
    }
    Some(image::imageops::crop_imm(image, x0, y0, x1 - x0, y1 - y0).to_image())
}

fn candidate_grids(answer: &str, width: u32, height: u32) -> Vec<TableGrid> {
    let mut grids: Vec<TableGrid> = parse_layout_blocks(answer, width, height)
        .iter()
        .filter_map(|block| html_table_grid(&block.content))
        .collect();
    if grids.is_empty() {
        if let Some(grid) = html_table_grid(answer) {
            grids.push(grid);
        }
    }
    grids
}

fn best_grid_for_width(grids: &[TableGrid], width: usize) -> Option<TableGrid> {
    grids
        .iter()
        .filter(|grid| grid.width() == width)
        .max_by_key(|grid| (grid.height(), grid_cells(grid)))
        .cloned()
        .or_else(|| {
            grids
                .iter()
                .max_by_key(|grid| (grid.height(), grid_cells(grid)))
                .cloned()
        })
}

fn grid_cells(grid: &TableGrid) -> usize {
    grid.rows
        .iter()
        .map(|row| row.iter().flatten().count())
        .sum()
}

/// Merge candidate data rows into `base`, preserving order and rejecting
/// duplicates, headers, totals rows and rows that fail the arithmetic check.
fn merge_candidate_rows(base: &mut TableGrid, candidate: &TableGrid) -> usize {
    if candidate.width() != base.width() {
        return 0;
    }
    let columns = detect_table_columns(base);
    let header_rows = columns
        .map(|columns| columns.header_rows)
        .unwrap_or(1)
        .min(base.height());
    let mut added = 0usize;
    for row in &candidate.rows {
        if row_is_empty(row)
            || row_has_headers(row)
            || row_looks_like_header(row)
            || row_is_totals(row)
        {
            continue;
        }
        let non_empty = row_non_empty(row);
        if non_empty < min_row_cells(base.width()) {
            continue;
        }
        let ordinal = row_ordinal(row);
        if let Some(ordinal) = ordinal {
            let existing = (header_rows..base.height())
                .find(|row_index| row_ordinal(&base.rows[*row_index]) == Some(ordinal));
            if let Some(row_index) = existing {
                if row_non_empty(&base.rows[row_index]) < non_empty
                    && rows_look_same(&base.rows[row_index], row, columns)
                    && row_is_arithmetically_valid(base, row, columns, header_rows)
                {
                    base.rows[row_index] = row.clone();
                    added += 1;
                }
                continue;
            }
        }
        if is_duplicate_row(base, row, columns, header_rows) {
            continue;
        }
        if !row_is_arithmetically_valid(base, row, columns, header_rows) {
            continue;
        }
        let insert_at = insertion_index(base, ordinal, header_rows);
        base.rows.insert(insert_at, row.clone());
        added += 1;
    }
    added
}

fn row_is_arithmetically_valid(
    base: &TableGrid,
    row: &[Option<TableCell>],
    columns: Option<TableColumns>,
    header_rows: usize,
) -> bool {
    let Some(columns) = columns else {
        return true;
    };
    let has_numeric = [
        columns.quantity,
        columns.price,
        columns.total,
        columns.vat_amount,
        columns.total_with_vat,
        columns.vat_rate,
    ]
    .into_iter()
    .flatten()
    .any(|column| {
        row.get(column)
            .and_then(Option::as_ref)
            .map(|cell| !cell.text.trim().is_empty())
            .unwrap_or(false)
    });
    if !has_numeric {
        return false;
    }
    let mut probe = base.clone();
    probe.rows = base.rows.iter().take(header_rows).cloned().collect();
    probe.rows.push(row.to_vec());
    let (checks, _) = analyze_table(&probe, 0);
    checks
        .iter()
        .any(|check| check.id.contains("_row_") && check.status != CheckStatus::Fail)
        && checks.iter().all(|check| check.status != CheckStatus::Fail)
}

fn rows_look_same(
    base_row: &[Option<TableCell>],
    candidate: &[Option<TableCell>],
    columns: Option<TableColumns>,
) -> bool {
    let Some(columns) = columns else {
        return true;
    };
    let Some(name_column) = columns.name else {
        return true;
    };
    let base_name = base_row
        .get(name_column)
        .and_then(Option::as_ref)
        .map(|cell| normalize_cell_text(&cell.text))
        .unwrap_or_default();
    let candidate_name = candidate
        .get(name_column)
        .and_then(Option::as_ref)
        .map(|cell| normalize_cell_text(&cell.text))
        .unwrap_or_default();
    if base_name.is_empty() || candidate_name.is_empty() {
        return true;
    }
    base_name.contains(&candidate_name) || candidate_name.contains(&base_name)
}

fn is_duplicate_row(
    base: &TableGrid,
    row: &[Option<TableCell>],
    columns: Option<TableColumns>,
    header_rows: usize,
) -> bool {
    let signature = row_signature(row);
    for existing in base.rows.iter().skip(header_rows) {
        if row_is_totals(existing) {
            continue;
        }
        if row_signature(existing) == signature {
            return true;
        }
    }
    let Some(columns) = columns else {
        return false;
    };
    let name_column = columns.name;
    let total_column = columns.total.or(columns.total_with_vat);
    for existing in base.rows.iter().skip(header_rows) {
        let same_name = name_column
            .and_then(|column| {
                let left = normalize_cell_text(existing.get(column)?.as_ref()?.text.as_str());
                let right = normalize_cell_text(row.get(column)?.as_ref()?.text.as_str());
                Some(!left.is_empty() && left == right)
            })
            .unwrap_or(false);
        if !same_name {
            continue;
        }
        let same_total = total_column
            .and_then(|column| {
                let left = parse_money_kopecks(
                    existing
                        .get(column)?
                        .as_ref()
                        .map(|cell| cell.text.as_str())
                        .unwrap_or(""),
                )?;
                let right = parse_money_kopecks(
                    row.get(column)?
                        .as_ref()
                        .map(|cell| cell.text.as_str())
                        .unwrap_or(""),
                )?;
                Some(left == right)
            })
            .unwrap_or(false);
        if same_total {
            return true;
        }
    }
    false
}

fn insertion_index(base: &TableGrid, ordinal: Option<u32>, header_rows: usize) -> usize {
    let totals = totals_row_index(base).unwrap_or(base.height());
    if let Some(ordinal) = ordinal {
        for row_index in header_rows..totals {
            if let Some(existing) = row_ordinal(&base.rows[row_index]) {
                if existing > ordinal {
                    return row_index;
                }
            }
        }
    }
    totals
}

fn row_signature(row: &[Option<TableCell>]) -> String {
    let mut parts = Vec::new();
    for cell in row.iter().flatten() {
        let text = normalize_cell_text(&cell.text);
        if !text.is_empty() {
            parts.push(text);
        }
    }
    parts.join("|")
}

fn row_non_empty(row: &[Option<TableCell>]) -> usize {
    row.iter()
        .flatten()
        .filter(|cell| !cell.text.trim().is_empty())
        .count()
}

fn row_is_empty(row: &[Option<TableCell>]) -> bool {
    row.iter().flatten().all(|cell| cell.text.trim().is_empty())
}

fn row_has_headers(row: &[Option<TableCell>]) -> bool {
    row.iter().flatten().any(|cell| cell.header)
}

fn row_looks_like_header(row: &[Option<TableCell>]) -> bool {
    let Some(text) = row
        .iter()
        .flatten()
        .map(|cell| cell.text.trim())
        .find(|text| !text.is_empty())
    else {
        return false;
    };
    let text = text.to_lowercase();
    text.starts_with('№')
        || text.contains("наименование")
        || text.contains("количество")
        || text.contains("кол-во")
        || text.contains("цена")
        || text.contains("стоимость")
        || text.contains("единица")
        || text.contains("код")
        || text.contains("условное")
}

fn min_row_cells(width: usize) -> usize {
    ((width as f64 * 0.2).ceil() as usize).clamp(2, 4)
}

fn row_ordinal(row: &[Option<TableCell>]) -> Option<u32> {
    let text = row.iter().flatten().find_map(|cell| {
        let text = cell.text.trim();
        (!text.is_empty()).then_some(text)
    })?;
    let text = text.trim_end_matches('.');
    if text.is_empty() || !text.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    text.parse().ok().filter(|value| *value <= 10_000)
}

fn row_is_totals(row: &[Option<TableCell>]) -> bool {
    let Some(text) = row
        .iter()
        .flatten()
        .map(|cell| cell.text.trim())
        .find(|text| !text.is_empty())
    else {
        return false;
    };
    let text = text.to_lowercase();
    text.contains("всего") || text.contains("итого") || text.contains("к оплате")
}

fn totals_row_index(grid: &TableGrid) -> Option<usize> {
    (0..grid.height()).find(|row| row_is_totals(&grid.rows[*row]))
}

fn totals_row_of(grid: &TableGrid) -> Option<Vec<Option<TableCell>>> {
    totals_row_index(grid).map(|row| grid.rows[row].clone())
}

fn try_add_totals_row(base: &mut TableGrid, row: &[Option<TableCell>]) -> bool {
    if row.len() != base.width() || has_totals_row(base) || !totals_row_valid(base, row) {
        return false;
    }
    base.rows.push(row.to_vec());
    true
}

fn try_add_totals_value(base: &mut TableGrid, value: i64) -> bool {
    let Some(column) = total_column(base) else {
        return false;
    };
    let mut row: Vec<Option<TableCell>> = (0..base.width()).map(|_| None).collect();
    row[0] = Some(TableCell {
        text: "Итого".to_string(),
        rowspan: 1,
        colspan: 1,
        header: false,
    });
    row[column] = Some(TableCell {
        text: format_totals_value(value),
        rowspan: 1,
        colspan: 1,
        header: false,
    });
    try_add_totals_row(base, &row)
}

fn format_totals_value(value: i64) -> String {
    ocr_core::format_money(value)
        .replace('\u{a0}', " ")
        .replace('.', ",")
}

fn totals_row_valid(base: &TableGrid, row: &[Option<TableCell>]) -> bool {
    if row.len() != base.width() {
        return false;
    }
    let mut probe = base.clone();
    probe.rows.push(row.to_vec());
    let (checks, _) = analyze_table(&probe, 0);
    if checks.iter().any(|check| check.status == CheckStatus::Fail) {
        return false;
    }
    if checks
        .iter()
        .any(|check| check.id.ends_with("_total") && check.status == CheckStatus::Pass)
    {
        return true;
    }
    let Some((column, sum)) = total_column_sum(base) else {
        return false;
    };
    row.get(column)
        .and_then(Option::as_ref)
        .and_then(|cell| parse_money_kopecks(&cell.text))
        .map(|value| (value - sum).unsigned_abs() <= 1)
        .unwrap_or_else(|| {
            row.iter()
                .flatten()
                .filter_map(|cell| parse_money_kopecks(&cell.text))
                .any(|value| (value - sum).unsigned_abs() <= 1)
        })
}

fn total_column(grid: &TableGrid) -> Option<usize> {
    if let Some(columns) = detect_table_columns(grid) {
        if let Some(column) = columns.total.or(columns.total_with_vat) {
            return Some(column);
        }
    }
    let header_rows = detect_table_columns(grid)
        .map(|columns| columns.header_rows)
        .unwrap_or(1)
        .min(grid.height());
    let mut found = None;
    for row in 0..header_rows {
        for (column, cell) in grid.rows[row].iter().enumerate() {
            let Some(cell) = cell else {
                continue;
            };
            let text = cell.text.to_lowercase();
            if text.contains("сумма") || text.contains("стоимость") {
                found = Some(column);
            }
        }
    }
    found
}

fn total_column_sum(grid: &TableGrid) -> Option<(usize, i64)> {
    let column = total_column(grid)?;
    let header_rows = detect_table_columns(grid)
        .map(|columns| columns.header_rows)
        .unwrap_or(1)
        .min(grid.height());
    let mut sum = 0i64;
    let mut count = 0usize;
    for row in header_rows..grid.height() {
        if row_is_totals(&grid.rows[row]) {
            continue;
        }
        if let Some(value) = parse_money_kopecks(grid.cell_text(row, column)) {
            sum += value;
            count += 1;
        }
    }
    (count > 0).then_some((column, sum))
}

fn totals_value_from_text(text: &str) -> Option<i64> {
    let text = html_to_text(text);
    let lower = text.to_lowercase();
    let position = lower
        .find("итого")
        .or_else(|| lower.find("всего"))
        .or_else(|| lower.find("к оплате"))?;
    let tail = &text[position..];
    let tokens: Vec<&str> = tail.split_whitespace().collect();
    let mut values = Vec::new();
    for token in &tokens {
        if let Some(value) = parse_money_kopecks(token) {
            values.push(value);
        }
    }
    for pair in tokens.windows(2) {
        if pair[0].chars().any(|ch| ch.is_alphabetic())
            || pair[1].chars().any(|ch| ch.is_alphabetic())
        {
            continue;
        }
        let candidate = format!("{} {}", pair[0], pair[1]);
        if let Some(value) = parse_money_kopecks(&candidate) {
            values.push(value);
        }
    }
    values.into_iter().max()
}

fn table_checks_pass(grid: &TableGrid) -> bool {
    analyze_table(grid, 0)
        .0
        .iter()
        .all(|check| check.status != CheckStatus::Fail)
}

fn missing_document_fields(report: &QualityReport) -> BTreeSet<FieldKind> {
    [
        FieldKind::SellerInn,
        FieldKind::BuyerInn,
        FieldKind::InvoiceNumber,
        FieldKind::InvoiceDate,
    ]
    .into_iter()
    .filter(|kind| !report.fields.contains_key(kind.as_str()))
    .collect()
}

/// Replace page content and the JPEG the model saw. Parallel slices must line
/// up; missing entries are ignored.
pub fn apply_replacements(
    pages: &mut [PageQualityInput],
    page_jpegs: &mut [Vec<u8>],
    replacements: &[PageReplacement],
) {
    for replacement in replacements {
        let Some(index) = pages
            .iter()
            .position(|page| page.source_index == replacement.source_index)
        else {
            continue;
        };
        let page = &mut pages[index];
        page.finish_reason = replacement.finish_reason.clone();
        page.width = replacement.width;
        page.height = replacement.height;
        page.blocks = parse_layout_blocks(&replacement.html, replacement.width, replacement.height);
        if let Some(jpeg) = page_jpegs.get_mut(index) {
            *jpeg = replacement.jpeg.clone();
        }
    }
}

/// Run one blocking request while polling `cancel`.
fn recognize_cancellable(
    server: &OcrServer,
    jpeg: &[u8],
    max_tokens: u32,
    cancel: &AtomicBool,
) -> Result<ocr_engine::ChatResponse> {
    std::thread::scope(|scope| {
        let handle = scope.spawn(|| server.recognize_jpeg_meta(jpeg, max_tokens));
        while !handle.is_finished() {
            if cancel.load(Ordering::Relaxed) {
                server.kill();
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        match handle.join() {
            Ok(result) => result,
            Err(_) => Err(anyhow!("llama-server request thread panicked")),
        }
    })
}

/// Build a trigger-only report for tests and callers that need the reasons.
pub fn trigger_report(
    pages: &[PageQualityInput],
    completeness: &[CompletenessPage],
    report: &QualityReport,
    mode: CoveragePass,
) -> Vec<(u32, String)> {
    pages
        .iter()
        .filter_map(|page| {
            let entry = completeness
                .iter()
                .find(|entry| entry.page == page.page_number);
            page_trigger(page, entry, report, mode).map(|reason| (page.page_number, reason))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ocr_core::{CompletenessPage, Confidence, FieldReport, QualityStatus};

    fn block(index: usize, text: &str) -> LayoutBlock {
        LayoutBlock {
            bbox: [0, index as u32 * 20, 500, index as u32 * 20 + 20],
            label: "Text".to_string(),
            content: format!("<p>{text}</p>"),
            text: text.to_string(),
        }
    }

    fn table_block(index: usize, html: &str) -> LayoutBlock {
        LayoutBlock {
            bbox: [0, index as u32 * 20, 500, index as u32 * 20 + 20],
            label: "Table".to_string(),
            content: html.to_string(),
            text: ocr_core::html_to_text(html),
        }
    }

    fn invoice_table(rows: usize, totals: bool) -> String {
        let mut html = String::from(
            "<table><tr><th>Количество</th><th>Цена</th><th>Стоимость без налога</th></tr>",
        );
        for row in 0..rows {
            html.push_str(&format!("<tr><td>1</td><td>10.00</td><td>10.00</td></tr>"));
            let _ = row;
        }
        if totals {
            html.push_str("<tr><td colspan=\"2\">Итого</td><td>100.00</td></tr>");
        }
        html.push_str("</table>");
        html
    }

    fn page(blocks: Vec<LayoutBlock>) -> PageQualityInput {
        PageQualityInput {
            page_number: 1,
            source_index: 0,
            rotation: ocr_core::Rotation::None,
            finish_reason: None,
            width: 1000,
            height: 1400,
            blocks,
        }
    }

    fn completeness(_status: QualityStatus, coverage: f64, issues: Vec<&str>) -> CompletenessPage {
        CompletenessPage {
            page: 1,
            ink_fraction: 0.1,
            covered_ink_fraction: coverage,
            uncovered_regions: Vec::new(),
            text_density_warnings: Vec::new(),
            model_health: Vec::new(),
            table_issues: issues.into_iter().map(str::to_string).collect(),
            missing_fields: Vec::new(),
            coverage_image: None,
        }
    }

    fn report_with(fields: &[(&str, &str)]) -> QualityReport {
        let mut report = QualityReport::new(
            "scan.pdf",
            "2026-12-02T00:00:00.000Z",
            ocr_core::DetailReport::default(),
        );
        for (name, value) in fields {
            report.fields.insert(
                (*name).to_string(),
                FieldReport {
                    value: (*value).to_string(),
                    confidence: Confidence::High,
                    votes: 1,
                    valid: Some(true),
                    page: 1,
                    original: None,
                    candidates: Vec::new(),
                },
            );
        }
        report
    }

    #[test]
    fn auto_triggers_only_for_actionable_issues() {
        let text = vec![block(0, "Счет-фактура № 1 от 01.01.2026")];
        let page = page(text);
        let report = report_with(&[("invoice_number", "1"), ("invoice_date", "01.01.2026")]);
        assert!(page_trigger(
            &page,
            Some(&completeness(QualityStatus::Pass, 0.95, Vec::new())),
            &report,
            CoveragePass::Auto
        )
        .is_none());
        assert!(page_trigger(
            &page,
            Some(&completeness(QualityStatus::Fail, 0.2, Vec::new())),
            &report,
            CoveragePass::Auto
        )
        .is_some());
        assert!(page_trigger(
            &page,
            Some(&completeness(
                QualityStatus::Warn,
                0.95,
                vec!["p1-02: possible missing table rows: expected 8, parsed 3"]
            )),
            &report,
            CoveragePass::Auto
        )
        .is_some());
        assert!(page_trigger(&page, None, &report, CoveragePass::Always).is_some());
        assert!(page_trigger(&page, None, &report, CoveragePass::Off).is_none());
    }

    #[test]
    fn totals_trigger_requires_a_self_contained_financial_table() {
        let short = page(vec![table_block(0, &invoice_table(2, false))]);
        let report = report_with(&[]);
        assert!(page_trigger(
            &short,
            Some(&completeness(
                QualityStatus::Warn,
                0.95,
                vec!["p1-01: no totals row"]
            )),
            &report,
            CoveragePass::Auto
        )
        .is_none());

        let long = page(vec![table_block(0, &invoice_table(6, false))]);
        let reason = page_trigger(
            &long,
            Some(&completeness(
                QualityStatus::Warn,
                0.95,
                vec!["p1-01: no totals row"],
            )),
            &report,
            CoveragePass::Auto,
        )
        .unwrap();
        assert!(reason.contains("totals"), "{reason}");
    }

    #[test]
    fn retry_must_improve_and_never_lose_coverage() {
        let old = PageMetrics {
            coverage: 0.21,
            rows: 0,
            totals: false,
            fields: BTreeSet::new(),
            text_chars: 100,
        };
        let good = PageMetrics {
            coverage: 0.98,
            rows: 7,
            totals: true,
            fields: BTreeSet::from([FieldKind::BuyerInn]),
            text_chars: 900,
        };
        assert!(retry_is_better(&old, &good, &BTreeSet::new()));
        let worse = PageMetrics {
            coverage: 0.15,
            rows: 7,
            totals: true,
            fields: BTreeSet::from([FieldKind::BuyerInn]),
            text_chars: 900,
        };
        assert!(!retry_is_better(&old, &worse, &BTreeSet::new()));
        let less_text = PageMetrics {
            coverage: 0.99,
            rows: 7,
            totals: true,
            fields: BTreeSet::new(),
            text_chars: 50,
        };
        assert!(!retry_is_better(&old, &less_text, &BTreeSet::new()));
    }

    #[test]
    fn document_budget_is_three_pages() {
        let pages: Vec<PageQualityInput> = (1..=5)
            .map(|page_number| PageQualityInput {
                page_number,
                source_index: page_number as usize - 1,
                rotation: ocr_core::Rotation::None,
                finish_reason: None,
                width: 1000,
                height: 1400,
                blocks: vec![block(0, "text")],
            })
            .collect();
        let entries: Vec<CompletenessPage> = (1..=5)
            .map(|page| CompletenessPage {
                page,
                ink_fraction: 0.1,
                covered_ink_fraction: 0.2,
                uncovered_regions: Vec::new(),
                text_density_warnings: Vec::new(),
                model_health: Vec::new(),
                table_issues: Vec::new(),
                missing_fields: Vec::new(),
                coverage_image: None,
            })
            .collect();
        let report = report_with(&[]);
        let triggered = trigger_report(&pages, &entries, &report, CoveragePass::Auto);
        assert_eq!(triggered.len(), 5);
        assert_eq!(triggered.len().min(MAX_RETRIES_PER_DOC), 3);
    }

    #[test]
    fn replacements_update_blocks_and_jpeg() {
        let mut pages = vec![page(vec![block(0, "старый")])];
        let mut jpegs = vec![vec![1, 2, 3]];
        let replacement = PageReplacement {
            source_index: 0,
            page_number: Some(1),
            rotation: ocr_core::Rotation::None,
            finish_reason: None,
            html: "<div data-bbox=\"0 0 100 100\"><p>новый</p></div>".to_string(),
            jpeg: vec![9, 9],
            width: 2000,
            height: 2800,
        };
        apply_replacements(&mut pages, &mut jpegs, &[replacement]);
        assert_eq!(pages[0].width, 2000);
        assert_eq!(pages[0].blocks[0].text, "новый");
        assert_eq!(jpegs[0], vec![9, 9]);
    }

    #[test]
    fn financial_header_fallback_tolerates_short_aliases() {
        let grid = html_table_grid(
            "<table><tr><th>Кол-во</th><th>Цена</th><th>Сумма</th></tr>\
             <tr><td>1</td><td>2</td><td>2</td></tr></table>",
        )
        .unwrap();
        assert!(is_financial(&grid));
        assert!(!has_totals_row(&grid));
    }

    fn merge_base() -> TableGrid {
        html_table_grid(
            "<table>\
             <tr><th>№</th><th>Наименование</th><th>Количество</th><th>Цена</th><th>Стоимость без налога</th></tr>\
             <tr><td>1</td><td>А</td><td>1</td><td>100,00</td><td>100,00</td></tr>\
             <tr><td>2</td><td>Б</td><td>1</td><td>200,00</td><td>200,00</td></tr>\
             <tr><td>3</td><td>В</td><td>1</td><td>300,00</td><td>300,00</td></tr>\
             </table>",
        )
        .unwrap()
    }

    #[test]
    fn bands_cover_the_table_with_overlap_and_respect_the_budget() {
        let ranges = band_ranges(3);
        assert_eq!(ranges.len(), 3);
        assert_eq!(ranges[0].0, 0.0);
        assert_eq!(ranges[2].1, 1.0);
        assert!(ranges[0].1 > 1.0 / 3.0);
        assert!(ranges[1].0 < 1.0 / 3.0);
        assert!(ranges[1].1 > 2.0 / 3.0);
        assert_eq!(targeted_band_count(13), 3);
        assert_eq!(targeted_band_count(7), 2);
        assert_eq!(MAX_TARGETED_REQUESTS, 3);
    }

    #[test]
    fn merge_adds_missing_rows_in_order_and_skips_duplicates() {
        let mut base = merge_base();
        let candidate = html_table_grid(
            "<table>\
             <tr><td>Наименование</td><td>Количество</td><td>Цена</td><td>Стоимость без налога</td></tr>\
             <tr><td>1</td><td>А</td><td>1</td><td>100,00</td><td>100,00</td></tr>\
             <tr><td>4</td><td>Г</td><td>1</td><td>400,00</td><td>400,00</td></tr>\
             <tr><td>5</td><td>Д</td><td>1</td><td>500,00</td><td>500,00</td></tr>\
             </table>",
        )
        .unwrap();
        assert_eq!(merge_candidate_rows(&mut base, &candidate), 2);
        assert_eq!(base.height(), 6);
        assert_eq!(base.cell_text(4, 1), "Г");
        assert_eq!(base.cell_text(5, 1), "Д");
        assert_eq!(base.cell_text(4, 0), "4");
    }

    #[test]
    fn merge_replaces_a_truncated_row_but_rejects_garbled_rows() {
        let mut base = html_table_grid(
            "<table>\
             <tr><th>№</th><th>Наименование</th><th>Количество</th><th>Цена</th><th>Стоимость без налога</th></tr>\
             <tr><td>1</td><td>А</td><td>1</td><td>100,00</td><td>100,00</td></tr>\
             <tr><td>2</td><td>Б</td><td>1</td><td>200,00</td><td>200,00</td></tr>\
             <tr><td>3</td><td>В</td><td>1</td><td>300,00</td></tr>\
             </table>",
        )
        .unwrap();
        let candidate = html_table_grid(
            "<table>\
             <tr><td>3</td><td>В</td><td>1</td><td>300,00</td><td>300,00</td></tr>\
             <tr><td>4</td><td>Г</td><td>1</td><td>400,00</td><td>999,00</td></tr>\
             <tr><td>5</td><td>Д</td><td>1</td></tr>\
             </table>",
        )
        .unwrap();
        assert_eq!(merge_candidate_rows(&mut base, &candidate), 1);
        assert_eq!(base.cell_text(3, 4), "300,00");
        assert_eq!(base.height(), 4);
        assert!(!has_false_rows(&base));
    }

    fn has_false_rows(grid: &TableGrid) -> bool {
        (0..grid.height()).any(|row| {
            let text = row_signature(&grid.rows[row]);
            text.contains("999,00") || text.contains("Г") || text.contains("Д")
        })
    }

    #[test]
    fn merge_rejects_width_mismatch_and_duplicate_only_candidates() {
        let mut base = merge_base();
        let duplicate = html_table_grid(
            "<table><tr><td>2</td><td>Б</td><td>1</td><td>200,00</td><td>200,00</td></tr></table>",
        )
        .unwrap();
        assert_eq!(merge_candidate_rows(&mut base, &duplicate), 0);
        assert_eq!(base.height(), 4);

        let narrow = html_table_grid(
            "<table><tr><td>4</td><td>Г</td><td>1</td><td>400,00</td></tr></table>",
        )
        .unwrap();
        assert_eq!(merge_candidate_rows(&mut base, &narrow), 0);
        assert_eq!(base.height(), 4);
    }

    #[test]
    fn totals_only_crop_adds_the_printed_value() {
        let mut grid = html_table_grid(
            "<table>\
             <tr><th>№</th><th>Наименование</th><th>Кол-во</th><th>Ед.</th><th>Цена</th><th>Сумма</th></tr>\
             <tr><td>1</td><td>Услуга</td><td>1</td><td>мес</td><td>3 812,08</td><td>3 812,08</td></tr>\
             <tr><td>2</td><td>Услуга</td><td>1</td><td>мес</td><td>3 830,09</td><td>3 830,09</td></tr>\
             </table>",
        )
        .unwrap();
        assert!(!has_totals_row(&grid));
        assert!(try_add_totals_value(&mut grid, 764_217));
        assert!(has_totals_row(&grid));
        assert_eq!(grid.cell_text(3, 0), "Итого");
        assert_eq!(grid.cell_text(3, 5), "7 642,17");
    }

    #[test]
    fn totals_text_and_wrong_total_are_validated() {
        assert_eq!(totals_value_from_text("Итого: 7 642,17"), Some(764_217));
        assert_eq!(
            totals_value_from_text("Всего оказано услуг 6, на сумму 7 642,17 руб."),
            Some(764_217)
        );
        assert_eq!(
            totals_value_from_text("<p>Итого: 7 642,17</p>"),
            Some(764_217)
        );
        let mut grid = html_table_grid(
            "<table>\
             <tr><th>№</th><th>Наименование</th><th>Кол-во</th><th>Ед.</th><th>Цена</th><th>Сумма</th></tr>\
             <tr><td>1</td><td>Услуга</td><td>1</td><td>мес</td><td>3 812,08</td><td>3 812,08</td></tr>\
             <tr><td>2</td><td>Услуга</td><td>1</td><td>мес</td><td>3 830,09</td><td>3 830,09</td></tr>\
             </table>",
        )
        .unwrap();
        assert!(!try_add_totals_value(&mut grid, 700_000));
        assert!(!has_totals_row(&grid));
    }

    #[test]
    fn targeted_trigger_requires_a_named_table_warning() {
        let rows_page = page(vec![table_block(0, &invoice_table(12, false))]);
        let no_issue = completeness(QualityStatus::Pass, 0.95, Vec::new());
        assert!(targeted_table_target(&rows_page, &no_issue).is_none());

        let rows_issue = completeness(
            QualityStatus::Warn,
            0.95,
            vec!["p1-01: possible missing table rows: expected 18, parsed 13"],
        );
        let target = targeted_table_target(&rows_page, &rows_issue).unwrap();
        assert!(target.want_rows);
        assert!(!target.want_totals);

        let totals_page = page(vec![table_block(0, &invoice_table(6, false))]);
        let totals_issue = completeness(QualityStatus::Warn, 0.95, vec!["p1-01: no totals row"]);
        let target = targeted_table_target(&totals_page, &totals_issue).unwrap();
        assert!(!target.want_rows);
        assert!(target.want_totals);

        let short = page(vec![table_block(
            0,
            "<table><tr><th>Подпись</th></tr><tr><td>Иванов</td></tr></table>",
        )]);
        assert!(targeted_table_target(&short, &totals_issue).is_none());
    }
}
