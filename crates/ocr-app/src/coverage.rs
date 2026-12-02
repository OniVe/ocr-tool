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

use anyhow::{anyhow, Result};
use image::codecs::jpeg::JpegEncoder;
use ocr_core::{
    clean_model_html, detect_table_columns, extract_fields, html_table_grid, parse_layout_blocks,
    CompletenessPage, CoveragePass, CoveragePassPage, CoveragePassReport, FieldKind, LayoutBlock,
    LogLevel, QualityReport, QualityStatus, TableGrid,
};
use ocr_engine::OcrServer;
use ocr_pdf::{PdfRenderer, RenderOptions};

use crate::completeness::analyze_coverage;
use crate::quality::PageQualityInput;

/// At most this many pages are retried per document.
pub const MAX_RETRIES_PER_DOC: usize = 3;
/// Retry resolution multiplier over the base DPI.
const RETRY_MULTIPLIER: u32 = 2;
/// Hard cap for the retry DPI.
const MAX_RETRY_DPI: u32 = 600;
/// JPEG quality matches the first pass.
const PAGE_JPEG_QUALITY: u8 = 90;
/// Lowest coverage that auto still treats as acceptable.
const LOW_COVERAGE: f64 = 0.85;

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

#[derive(Debug, Clone)]
pub struct CoverageOutcome {
    pub report: CoveragePassReport,
    pub replacements: Vec<PageReplacement>,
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
    if !settings.completeness {
        coverage
            .skipped
            .push("completeness is off; no coverage trigger".to_string());
        coverage.elapsed_ms = started.elapsed().as_millis() as u64;
        return CoverageOutcome {
            report: coverage,
            replacements,
        };
    }
    if !settings.coverage_pass.enabled() {
        coverage.skipped.push("coverage pass is off".to_string());
        coverage.elapsed_ms = started.elapsed().as_millis() as u64;
        return CoverageOutcome {
            report: coverage,
            replacements,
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
    coverage.elapsed_ms = started.elapsed().as_millis() as u64;
    if cancel.load(Ordering::Relaxed) && !coverage.skipped.iter().any(|line| line == "cancelled") {
        coverage.skipped.push("cancelled".to_string());
    }
    CoverageOutcome {
        report: coverage,
        replacements,
    }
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
}
