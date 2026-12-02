//! Document-level quality analysis and report assembly.
//!
//! Stage 1a runs on the first OCR pass only: parse the existing layout blocks,
//! extract header fields, validate INN/KPP, check table arithmetic and write the
//! `ocr-quality/v1` report. No extra OCR requests are made here.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::AtomicBool;

use ocr_core::{
    detect_table_columns, extract_fields, html_table_grid, html_to_text, now_rfc3339,
    parse_layout_blocks, run_checks, CheckStatus, Confidence, DetailPass, DetailReport,
    FieldCandidate, FieldKind, FieldReport, LayoutBlock, LogLevel, PageQualityStats, QualityReport,
    QualitySettings, QualitySummary, Rotation, TableGrid,
};
use ocr_engine::OcrServer;
use ocr_pdf::PdfRenderer;

/// One page's parsed first-pass layout.
#[derive(Debug, Clone)]
pub struct PageQualityInput {
    pub page_number: u32,
    /// Zero-based index in the source PDF; 0 for images.
    pub source_index: usize,
    /// Concrete rotation applied by the first pass (never `Auto` in the app).
    pub rotation: Rotation,
    pub finish_reason: Option<String>,
    pub width: u32,
    pub height: u32,
    pub blocks: Vec<LayoutBlock>,
}

/// One parsed table on a page, used to replace its grid after fusion.
#[derive(Debug, Clone)]
pub struct PageTable {
    pub page: u32,
    pub block_index: usize,
    pub bbox: [u32; 4],
    pub grid: TableGrid,
}

/// A table replacement prepared for the output writer (Stage 1b).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableReplacement {
    pub block_index: usize,
    pub html: String,
}

/// A single value rewrite in a Text block (Stage 1b).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeaderEdit {
    pub block_index: usize,
    pub old: String,
    pub new: String,
}

/// Content changes the report allows the writer to apply.
#[derive(Debug, Clone, Default)]
pub struct PageQuality {
    pub page_number: u32,
    pub table_replacements: Vec<TableReplacement>,
    pub header_edits: Vec<HeaderEdit>,
}

impl PageQuality {
    pub fn is_empty(&self) -> bool {
        self.table_replacements.is_empty() && self.header_edits.is_empty()
    }
}

/// Result of the quality stage for one document.
#[derive(Debug, Clone)]
pub struct DocumentQuality {
    pub report: QualityReport,
    pub pages: Vec<PageQuality>,
    pub tables: Vec<PageTable>,
    /// Merged first-pass fields (used as the base candidate by the detail pass).
    pub base_fields: BTreeMap<FieldKind, ocr_core::FieldHit>,
    /// Coverage PNGs written by the completeness stage (absolute paths).
    pub coverage_files: Vec<String>,
    /// First-pass page content replaced by the coverage pass.
    pub page_replacements: Vec<crate::coverage::PageReplacement>,
    /// Table grids merged by targeted crops after a rejected full-page retry.
    pub targeted_tables: Vec<crate::coverage::TargetedTable>,
}

impl DocumentQuality {
    pub fn page(&self, page_number: u32) -> Option<&PageQuality> {
        self.pages
            .iter()
            .find(|page| page.page_number == page_number)
    }

    pub fn has_replacements(&self) -> bool {
        self.pages.iter().any(|page| !page.is_empty())
    }
}

/// Run the first-pass analysis. `base_scale` is the effective base DPI for a
/// PDF or `1` for an image.
pub fn analyze_first_pass(
    source: &str,
    pages: &[PageQualityInput],
    settings: &QualitySettings,
    base_scale: u32,
) -> DocumentQuality {
    let mut report = QualityReport::new(
        source,
        now_rfc3339(),
        DetailReport {
            enabled: settings.detail_pass.enabled(),
            mode: settings.detail_pass.as_str().to_string(),
            scales: settings.extra_scales(),
            base_scale,
            regions: Vec::new(),
            requests: 0,
            elapsed_ms: 0,
            skipped: Vec::new(),
        },
    );

    let mut merged_fields: BTreeMap<FieldKind, ocr_core::FieldHit> = BTreeMap::new();
    let mut tables: Vec<TableGrid> = Vec::new();
    let mut page_tables: Vec<PageTable> = Vec::new();
    let mut field_pages: BTreeMap<FieldKind, u32> = BTreeMap::new();
    let mut page_quality = Vec::with_capacity(pages.len());

    for page in pages {
        let fields = extract_fields(&page.blocks);
        for (kind, hit) in fields {
            let better = match merged_fields.get(&kind) {
                None => true,
                Some(existing) => existing.valid == Some(false) && hit.valid == Some(true),
            };
            if better {
                field_pages.insert(kind, page.page_number);
                merged_fields.insert(kind, hit);
            }
        }

        let mut table_blocks = 0usize;
        let mut table_cells = 0usize;
        for (block_index, block) in page.blocks.iter().enumerate() {
            if !block.label.eq_ignore_ascii_case("table") {
                continue;
            }
            table_blocks += 1;
            if let Some(grid) = html_table_grid(&block.content) {
                table_cells += grid
                    .rows
                    .iter()
                    .map(|row| row.iter().flatten().count())
                    .sum::<usize>();
                tables.push(grid.clone());
                page_tables.push(PageTable {
                    page: page.page_number,
                    block_index,
                    bbox: block.bbox,
                    grid,
                });
            }
        }

        report.pages.push(PageQualityStats {
            page: page.page_number,
            table_blocks,
            table_cells,
            fields: fields_count(page),
        });
        page_quality.push(PageQuality {
            page_number: page.page_number,
            table_replacements: Vec::new(),
            header_edits: Vec::new(),
        });
    }

    if settings.quality_checks {
        let (checks, warnings) = run_checks(&merged_fields, &tables);
        report.checks = checks;
        report.warnings = warnings;
    }

    for (kind, hit) in &merged_fields {
        let kind = *kind;
        let page = field_pages.get(&kind).copied().unwrap_or(1);
        let valid = hit.valid;
        let confidence = if valid == Some(false) {
            Confidence::Low
        } else {
            Confidence::High
        };
        report.fields.insert(
            kind.as_str().to_string(),
            FieldReport {
                value: hit.value.clone(),
                confidence,
                votes: 1,
                valid,
                page,
                original: None,
                candidates: vec![FieldCandidate {
                    value: hit.value.clone(),
                    scale: base_scale,
                    valid,
                    source: "base".to_string(),
                }],
            },
        );
    }

    DocumentQuality {
        report,
        pages: page_quality,
        tables: page_tables,
        base_fields: merged_fields,
        coverage_files: Vec::new(),
        page_replacements: Vec::new(),
        targeted_tables: Vec::new(),
    }
}

/// Full quality stage: first-pass checks plus, when allowed, the multi-scale
/// detail pass. Individual detail failures stay warnings; only a broken source
/// or a cancelled job shortens the pass.
#[allow(clippy::too_many_arguments)]
pub fn analyze_document(
    file: &Path,
    is_pdf: bool,
    password: Option<&str>,
    renderer: Option<&PdfRenderer>,
    server: &OcrServer,
    pages: &[PageQualityInput],
    page_jpegs: &[&[u8]],
    settings: &QualitySettings,
    base_dpi: u32,
    max_pixels: u64,
    max_tokens: u32,
    cpu_only: bool,
    output_dir: &Path,
    stem: &str,
    cancel: &AtomicBool,
    log: &mut dyn FnMut(LogLevel, String),
) -> anyhow::Result<DocumentQuality> {
    let mut current_pages: Vec<PageQualityInput> = pages.to_vec();
    let mut current_jpegs: Vec<Vec<u8>> = page_jpegs.iter().map(|jpeg| jpeg.to_vec()).collect();
    let mut quality = analyze_first_pass(
        &file.display().to_string(),
        &current_pages,
        settings,
        base_dpi,
    );

    // A lightweight completeness probe runs before the detail pass so the
    // coverage retry can fix the page that detail would otherwise inspect.
    // The final report is rebuilt after the retry (and after detail).
    let mut probe_report: Option<ocr_core::CompletenessReport> = None;
    if settings.completeness {
        let probe_settings = QualitySettings {
            coverage_image: false,
            ..settings.clone()
        };
        let refs: Vec<&[u8]> = current_jpegs.iter().map(Vec::as_slice).collect();
        match crate::completeness::analyze_completeness(
            &current_pages,
            &refs,
            &quality.report,
            &probe_settings,
            output_dir,
            stem,
        ) {
            Ok(outcome) => probe_report = Some(outcome.report),
            Err(error) => {
                log(
                    LogLevel::Warning,
                    format!("completeness probe failed: {error:#}"),
                );
            }
        }
    }

    let probe_pages: &[ocr_core::CompletenessPage] = probe_report
        .as_ref()
        .map(|report| report.pages.as_slice())
        .unwrap_or(&[]);
    let coverage = crate::coverage::run_coverage_pass(
        file,
        is_pdf,
        password,
        renderer,
        server,
        &current_pages,
        probe_pages,
        &quality.report,
        settings,
        base_dpi,
        max_pixels,
        max_tokens,
        cancel,
        log,
    );
    let mut coverage_changed = false;
    if !coverage.replacements.is_empty() {
        crate::coverage::apply_replacements(
            &mut current_pages,
            &mut current_jpegs,
            &coverage.replacements,
        );
        coverage_changed = true;
    }
    for table in &coverage.targeted {
        let Some(page) = current_pages
            .iter_mut()
            .find(|page| page.source_index == table.source_index)
        else {
            continue;
        };
        let Some(block) = page.blocks.get_mut(table.block_index) else {
            continue;
        };
        block.content = table.html.clone();
        block.text = html_to_text(&table.html);
        coverage_changed = true;
    }
    if coverage_changed {
        quality = analyze_first_pass(
            &file.display().to_string(),
            &current_pages,
            settings,
            base_dpi,
        );
        quality.page_replacements = coverage.replacements.clone();
        quality.targeted_tables = coverage.targeted.clone();
    }
    if coverage.report.requests > 0 {
        let replaced = coverage
            .report
            .pages
            .iter()
            .filter(|page| page.applied)
            .count();
        log(
            LogLevel::Info,
            format!(
                "coverage pass: {} request(s), {} page(s) replaced in {:.1}s",
                coverage.report.requests,
                replaced,
                coverage.report.elapsed_ms as f64 / 1000.0
            ),
        );
    }
    for warning in coverage.report.warnings.iter().take(10) {
        log(LogLevel::Warning, warning.clone());
    }
    quality.report.coverage_pass = Some(coverage.report);

    let mut run_detail = true;
    if !settings.detail_pass.enabled() {
        mark_detail_skipped(&mut quality.report, "detail pass is off");
        run_detail = false;
    } else if cpu_only && settings.detail_on_cpu == ocr_core::DetailOnCpu::Skip {
        let reason = "detail pass skipped on CPU (use --detail-on-cpu allow to enable)";
        mark_detail_skipped(&mut quality.report, reason);
        log(LogLevel::Warning, reason.to_string());
        run_detail = false;
    } else if settings.detail_pass == DetailPass::Auto {
        let decision = auto_detail_decision(&quality.report, &current_pages);
        if !decision.needed {
            let reason = "auto: first-pass checks passed; use always to force";
            mark_detail_skipped(&mut quality.report, reason);
            log(LogLevel::Info, reason.to_string());
            run_detail = false;
        } else {
            log(
                LogLevel::Info,
                format!("auto: detail pass needed ({})", decision.reasons.join("; ")),
            );
        }
    }

    if run_detail {
        match crate::detail::run_detail_pass(
            file,
            is_pdf,
            password,
            renderer,
            server,
            &current_pages,
            &quality.base_fields,
            &quality.tables,
            settings,
            base_dpi,
            max_pixels,
            max_tokens,
            cancel,
            log,
        ) {
            Ok(outcome) => {
                crate::detail::merge_into_report(
                    &mut quality.report,
                    &outcome,
                    settings.quality_checks,
                );
                quality.pages = outcome.pages;
                for warning in outcome.warnings.iter().take(10) {
                    log(LogLevel::Warning, warning.clone());
                }
                log(
                    LogLevel::Info,
                    format!(
                        "detail pass: {} request(s), {} region(s) in {:.1}s",
                        outcome.detail.requests,
                        outcome.detail.regions.len(),
                        outcome.detail.elapsed_ms as f64 / 1000.0
                    ),
                );
            }
            Err(error) => {
                let reason = format!("detail pass failed; first-pass checks kept: {error:#}");
                mark_detail_skipped(&mut quality.report, &reason);
                log(LogLevel::Warning, reason);
            }
        }
    }

    append_targeted_replacements(&mut quality);

    if settings.completeness {
        let refs: Vec<&[u8]> = current_jpegs.iter().map(Vec::as_slice).collect();
        match crate::completeness::analyze_completeness(
            &current_pages,
            &refs,
            &quality.report,
            settings,
            output_dir,
            stem,
        ) {
            Ok(outcome) => {
                if let Some(coverage) = completeness_coverage(&outcome.report) {
                    let regions: usize = outcome
                        .report
                        .pages
                        .iter()
                        .map(|page| page.uncovered_regions.len())
                        .sum();
                    log(
                        LogLevel::Info,
                        format!(
                            "completeness: coverage {:.1}%, {} suspicious region(s)",
                            coverage * 100.0,
                            regions
                        ),
                    );
                }
                quality.report.completeness = Some(outcome.report);
                quality.coverage_files = outcome.files;
            }
            Err(error) => {
                quality
                    .report
                    .warnings
                    .push(format!("completeness failed: {error:#}"));
                log(LogLevel::Warning, format!("completeness failed: {error:#}"));
            }
        }
    }
    Ok(quality)
}

fn append_targeted_replacements(quality: &mut DocumentQuality) {
    let targeted = quality.targeted_tables.clone();
    for table in targeted {
        let Some(page) = quality
            .pages
            .iter_mut()
            .find(|page| page.page_number == table.page_number)
        else {
            continue;
        };
        if page
            .table_replacements
            .iter()
            .any(|replacement| replacement.block_index == table.block_index)
        {
            continue;
        }
        page.table_replacements.push(TableReplacement {
            block_index: table.block_index,
            html: table.html,
        });
    }
}

fn completeness_coverage(report: &ocr_core::CompletenessReport) -> Option<f64> {
    report
        .pages
        .iter()
        .filter(|page| page.ink_fraction > 0.0)
        .map(|page| page.covered_ink_fraction)
        .fold(None, |current: Option<f64>, value| {
            Some(current.map(|current| current.min(value)).unwrap_or(value))
        })
}

fn fields_count(page: &PageQualityInput) -> usize {
    extract_fields(&page.blocks).len()
}

/// Parse the layout blocks of already recognized pages.
///
/// Tuple order: `(page number, source page index, rotation, html, width,
/// height)`. A missing page number means page 1 (single-image input).
pub fn page_inputs(
    pages: &[(Option<u32>, usize, Rotation, &str, u32, u32)],
) -> Vec<PageQualityInput> {
    pages
        .iter()
        .enumerate()
        .map(
            |(index, (page_number, source_index, rotation, html, width, height))| {
                PageQualityInput {
                    page_number: page_number.unwrap_or(index as u32 + 1),
                    source_index: *source_index,
                    rotation: *rotation,
                    finish_reason: None,
                    width: *width,
                    height: *height,
                    blocks: parse_layout_blocks(html, *width, *height),
                }
            },
        )
        .collect()
}

/// Compact human-readable quality line for the log.
pub fn summary_line(report: &QualityReport) -> String {
    let passed = report
        .checks
        .iter()
        .filter(|check| check.status == CheckStatus::Pass)
        .count();
    let failed = report
        .checks
        .iter()
        .filter(|check| check.status == CheckStatus::Fail)
        .count();
    format!(
        "quality: {} ({} pass, {} fail, {} warning(s))",
        report.status().as_str().to_uppercase(),
        passed,
        failed,
        report.warnings.len()
    )
}

/// Stable relative report name for `_meta.json`.
pub fn report_file_name(stem: &str) -> String {
    format!("{stem}_quality.json")
}

/// Fields that carry a validated checksum; used by the detail pass.
pub fn validated_fields(report: &QualityReport) -> BTreeSet<String> {
    report
        .fields
        .iter()
        .filter(|(_, field)| field.valid == Some(true))
        .map(|(name, _)| name.clone())
        .collect()
}

/// Build a summary that says whether the report file exists.
pub fn summary(report: &QualityReport, report_path: Option<String>) -> QualitySummary {
    report.summary(report_path)
}

/// Append the checks section inside a full HTML document.
pub fn append_html_section(document: &str, section: &str) -> String {
    if let Some(position) = document.rfind("</body>") {
        let mut out = String::with_capacity(document.len() + section.len());
        out.push_str(&document[..position]);
        out.push_str(section);
        out.push_str(&document[position..]);
        out
    } else {
        let mut out = document.to_string();
        out.push_str(section);
        out
    }
}

/// Make sure `Text` block edits do not touch a value that occurs more than
/// once on the page (ambiguous mapping).
pub fn unique_block_for_value(blocks: &[LayoutBlock], value: &str) -> Option<usize> {
    let mut found = None;
    for (index, block) in blocks.iter().enumerate() {
        if block.text.contains(value) || block.content.contains(value) {
            if found.is_some() {
                return None;
            }
            found = Some(index);
        }
    }
    found
}

/// Record a real skip reason; reports never inherit the old Stage 1a seed.
pub fn mark_detail_skipped(report: &mut QualityReport, reason: &str) {
    report.detail_pass.skipped.push(reason.to_string());
}

/// Whether `--detail-pass auto` should run for this first-pass result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoDetailDecision {
    pub needed: bool,
    pub reasons: Vec<String>,
}

/// `auto` runs only when the first pass needs a second look: a failed/warned
/// check, a missing critical field, an unparseable table, or a table whose
/// rows/totals were not recognized.
pub fn auto_detail_decision(
    report: &QualityReport,
    pages: &[PageQualityInput],
) -> AutoDetailDecision {
    let mut reasons = Vec::new();
    for check in &report.checks {
        if matches!(
            check.status,
            CheckStatus::Fail | CheckStatus::Warn | CheckStatus::Skip
        ) {
            reasons.push(format!("check {} is {}", check.id, check.status.as_str()));
        }
    }
    if !report.warnings.is_empty() {
        reasons.push(format!("{} first-pass warning(s)", report.warnings.len()));
    }

    let has = |kind: FieldKind| report.fields.contains_key(kind.as_str());
    for (kind, label) in [
        (FieldKind::SellerInn, "seller INN"),
        (FieldKind::BuyerInn, "buyer INN"),
        (FieldKind::InvoiceNumber, "invoice number"),
        (FieldKind::InvoiceDate, "invoice date"),
    ] {
        if !has(kind) {
            reasons.push(format!("missing {label}"));
        }
    }
    for (inn_kind, kpp_kind, label) in [
        (FieldKind::SellerInn, FieldKind::SellerKpp, "seller KPP"),
        (FieldKind::BuyerInn, FieldKind::BuyerKpp, "buyer KPP"),
    ] {
        if let Some(inn) = report.fields.get(inn_kind.as_str()) {
            let digits = inn.value.chars().filter(|ch| ch.is_ascii_digit()).count();
            if digits == 10 && !has(kpp_kind) {
                reasons.push(format!("missing {label}"));
            }
        }
    }

    let mut table_index = 0usize;
    for page in pages {
        for block in &page.blocks {
            if !block.label.eq_ignore_ascii_case("table") {
                continue;
            }
            let Some(grid) = html_table_grid(&block.content) else {
                reasons.push(format!(
                    "page {}: Table block is not parseable",
                    page.page_number
                ));
                continue;
            };
            let columns = detect_table_columns(&grid);
            let prefix = if table_index == 0 {
                "table".to_string()
            } else {
                format!("table_{}", table_index + 1)
            };
            table_index += 1;
            let Some(columns) = columns else {
                continue;
            };
            let row_prefix = format!("{prefix}_row_");
            let has_rows = report
                .checks
                .iter()
                .any(|check| check.id.starts_with(&row_prefix));
            let has_total = report
                .checks
                .iter()
                .any(|check| check.id == format!("{prefix}_total"));
            if !has_rows {
                reasons.push(format!(
                    "page {}: table rows not recognized",
                    page.page_number
                ));
            }
            if !has_total && columns.total.is_some() {
                reasons.push(format!(
                    "page {}: table totals not recognized",
                    page.page_number
                ));
            }
        }
    }

    AutoDetailDecision {
        needed: !reasons.is_empty(),
        reasons,
    }
}

/// The detail pass is skipped on CPU unless explicitly allowed.
pub fn detail_skip_reason(
    settings: &QualitySettings,
    device: ocr_core::Device,
) -> Option<&'static str> {
    if settings.detail_pass == DetailPass::Off {
        return Some("detail pass is off");
    }
    if device == ocr_core::Device::Cpu && settings.detail_on_cpu == ocr_core::DetailOnCpu::Skip {
        return Some("detail pass skipped on CPU (use --detail-on-cpu allow to enable)");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use ocr_core::{LayoutBlock, QualityReportMode};

    fn block(index: usize, label: &str, text: &str) -> LayoutBlock {
        LayoutBlock {
            bbox: [0, index as u32 * 20, 100, index as u32 * 20 + 20],
            label: label.to_string(),
            content: format!("<p>{text}</p>"),
            text: text.to_string(),
        }
    }

    fn table_block(index: usize, html: &str) -> LayoutBlock {
        LayoutBlock {
            bbox: [0, index as u32 * 20, 100, index as u32 * 20 + 20],
            label: "Table".to_string(),
            content: html.to_string(),
            text: ocr_core::html_to_text(html),
        }
    }

    const INVOICE_TABLE: &str = r#"<table>
      <thead><tr><th>Код товара</th><th>Наименование</th><th>Количество</th><th>Цена</th><th>Стоимость без налога</th><th>Налоговая ставка</th><th>Сумма налога</th><th>Стоимость с налогом</th></tr></thead>
      <tbody>
        <tr><td>00-00000091</td><td>Услуга</td><td>1,000</td><td>601 505.00</td><td>601 505.00</td><td>5%</td><td>30 075.25</td><td>631 580.25</td></tr>
        <tr><td colspan="4">Всего к оплате</td><td>601 505.00</td><td></td><td>30 075.25</td><td>631 580.25</td></tr>
      </tbody>
    </table>"#;

    fn auto_pages(include_buyer_inn: bool) -> Vec<PageQualityInput> {
        let mut blocks = vec![
            block(0, "Text", "Продавец: ООО \"Ромашка\""),
            block(1, "Text", "ИНН/КПП продавца 7701304585/771701001"),
            block(2, "Text", "Покупатель: ООО \"Лютик\""),
            block(3, "Text", "Счет-фактура № 47 от 30.09.2026"),
        ];
        if include_buyer_inn {
            blocks.push(block(4, "Text", "ИНН/КПП покупателя 3808156861/380843001"));
        }
        blocks.push(table_block(5, INVOICE_TABLE));
        vec![PageQualityInput {
            page_number: 1,
            source_index: 0,
            rotation: ocr_core::Rotation::None,
            finish_reason: None,
            width: 1000,
            height: 1400,
            blocks,
        }]
    }

    #[test]
    fn auto_runs_only_when_the_first_pass_needs_a_second_look() {
        let pages = auto_pages(true);
        let quality = analyze_first_pass("scan.pdf", &pages, &QualitySettings::default(), 192);
        let decision = auto_detail_decision(&quality.report, &pages);
        assert!(!decision.needed, "{:?}", decision.reasons);

        let missing = auto_pages(false);
        let quality = analyze_first_pass("scan.pdf", &missing, &QualitySettings::default(), 192);
        let decision = auto_detail_decision(&quality.report, &missing);
        assert!(decision.needed);
        assert!(decision
            .reasons
            .iter()
            .any(|reason| reason.contains("buyer INN")));

        let mut failed = auto_pages(true);
        failed[0].blocks.retain(|block| block.label != "Table");
        failed[0].blocks.push(table_block(
            5,
            &INVOICE_TABLE.replace(
                "<td>30 075.25</td><td>631 580.25</td>",
                "<td>30 075.35</td><td>631 580.25</td>",
            ),
        ));
        let quality = analyze_first_pass("scan.pdf", &failed, &QualitySettings::default(), 192);
        let decision = auto_detail_decision(&quality.report, &failed);
        assert!(decision.needed);
        assert!(decision
            .reasons
            .iter()
            .any(|reason| reason.contains("fail")));
    }

    #[test]
    fn skip_reasons_do_not_include_the_old_stage1a_pending_line() {
        let pages = auto_pages(true);
        let off = QualitySettings {
            detail_pass: DetailPass::Off,
            ..QualitySettings::default()
        };
        let mut off_quality = analyze_first_pass("scan.pdf", &pages, &off, 192);
        assert!(off_quality.report.detail_pass.skipped.is_empty());
        mark_detail_skipped(&mut off_quality.report, "detail pass is off");
        assert!(off_quality
            .report
            .detail_pass
            .skipped
            .iter()
            .any(|reason| reason == "detail pass is off"));
        assert!(!off_quality
            .report
            .detail_pass
            .skipped
            .iter()
            .any(|reason| reason.contains("multi-scale pass pending")));

        let mut auto_quality =
            analyze_first_pass("scan.pdf", &pages, &QualitySettings::default(), 192);
        assert!(auto_quality.report.detail_pass.skipped.is_empty());
        mark_detail_skipped(
            &mut auto_quality.report,
            "auto: first-pass checks passed; use always to force",
        );
        assert!(auto_quality
            .report
            .detail_pass
            .skipped
            .iter()
            .any(|reason| reason.contains("auto: first-pass checks passed")));
        assert!(!auto_quality
            .report
            .detail_pass
            .skipped
            .iter()
            .any(|reason| reason.contains("multi-scale pass pending")));
    }

    #[test]
    fn auto_table_indices_skip_non_financial_tables() {
        let mut pages = auto_pages(true);
        let table_position = pages[0].blocks.len() - 1;
        pages[0].blocks.insert(
            table_position,
            table_block(9, "<table><tr><td>Примечание</td></tr></table>"),
        );
        let quality = analyze_first_pass("scan.pdf", &pages, &QualitySettings::default(), 192);
        let decision = auto_detail_decision(&quality.report, &pages);
        assert!(!decision.needed, "{:?}", decision.reasons);
    }

    #[test]
    fn auto_still_runs_for_an_unparseable_or_incomplete_table() {
        let mut pages = auto_pages(true);
        pages[0].blocks.retain(|block| block.label != "Table");
        pages[0].blocks.push(block(5, "Table", "not a table"));
        let quality = analyze_first_pass("scan.pdf", &pages, &QualitySettings::default(), 192);
        let decision = auto_detail_decision(&quality.report, &pages);
        assert!(decision.needed);
        assert!(decision
            .reasons
            .iter()
            .any(|reason| reason.contains("not parseable")));
    }

    #[test]
    fn auto_does_not_require_a_kpp_for_a_twelve_digit_entrepreneur() {
        let mut pages = auto_pages(true);
        pages[0].blocks.retain(|block| {
            !block.text.contains("7701304585") && !block.text.contains("3808156861")
        });
        pages[0]
            .blocks
            .push(block(6, "Text", "ИНН/КПП продавца 381806162946"));
        pages[0]
            .blocks
            .push(block(7, "Text", "ИНН/КПП покупателя 3808156861/380843001"));
        let quality = analyze_first_pass("scan.pdf", &pages, &QualitySettings::default(), 192);
        let decision = auto_detail_decision(&quality.report, &pages);
        assert!(
            !decision
                .reasons
                .iter()
                .any(|reason| reason.contains("seller KPP")),
            "{:?}",
            decision.reasons
        );
    }

    fn sample_pages() -> Vec<PageQualityInput> {
        vec![PageQualityInput {
            page_number: 1,
            source_index: 0,
            rotation: ocr_core::Rotation::None,
            finish_reason: None,
            width: 1000,
            height: 1400,
            blocks: vec![
                block(0, "Text", "Продавец: ООО \"Ромашка\""),
                block(1, "Text", "ИНН/КПП продавца 7701304585/771701001"),
                block(
                    2,
                    "Table",
                    "Количество Цена Стоимость без налога 1,000 601 505.00 601 505.00",
                ),
            ],
        }]
    }

    #[test]
    fn first_pass_builds_fields_and_checks_without_requests() {
        let quality = analyze_first_pass(
            "scan.pdf",
            &sample_pages(),
            &QualitySettings::default(),
            192,
        );
        assert_eq!(quality.report.detail_pass.requests, 0);
        assert!(quality.report.detail_pass.enabled);
        assert!(quality.report.detail_pass.skipped.is_empty());
        assert_eq!(quality.report.fields["seller_inn"].value, "7701304585");
        assert!(quality
            .report
            .checks
            .iter()
            .any(|check| check.id == "inn_seller"));
        assert_eq!(quality.report.status(), ocr_core::QualityStatus::Pass);
        assert!(!quality.has_replacements());
    }

    #[test]
    fn checks_can_be_disabled_without_losing_the_report() {
        let settings = QualitySettings {
            quality_checks: false,
            ..QualitySettings::default()
        };
        let quality = analyze_first_pass("scan.pdf", &sample_pages(), &settings, 192);
        assert!(quality.report.checks.is_empty());
        assert!(quality.report.fields.contains_key("seller_inn"));
    }

    #[test]
    fn report_off_keeps_checks_but_writes_no_file_mode() {
        let settings = QualitySettings {
            quality_report: QualityReportMode::Off,
            ..QualitySettings::default()
        };
        let quality = analyze_first_pass("scan.pdf", &sample_pages(), &settings, 192);
        assert!(quality
            .report
            .checks
            .iter()
            .any(|check| check.id == "inn_seller"));
        assert!(!settings.quality_report.writes_json());
        assert!(!settings.quality_report.writes_markdown());
    }

    #[test]
    fn html_section_is_inserted_before_body_close() {
        let document = "<html><body><p>x</p></body></html>";
        let out = append_html_section(document, "<section>q</section>");
        assert!(out.contains("<p>x</p><section>q</section></body>"));
    }

    #[test]
    fn cpu_skip_and_off_are_recognized_before_any_request() {
        let settings = QualitySettings::default();
        assert!(detail_skip_reason(&settings, ocr_core::Device::Cpu).is_some());
        assert!(detail_skip_reason(&settings, ocr_core::Device::Gpu).is_none());
        let allowed = QualitySettings {
            detail_on_cpu: ocr_core::DetailOnCpu::Allow,
            ..QualitySettings::default()
        };
        assert!(detail_skip_reason(&allowed, ocr_core::Device::Cpu).is_none());
        let off = QualitySettings {
            detail_pass: DetailPass::Off,
            ..QualitySettings::default()
        };
        assert!(detail_skip_reason(&off, ocr_core::Device::Gpu).is_some());
    }

    #[test]
    fn ambiguous_values_are_not_mapped_to_one_block() {
        let blocks = vec![
            block(0, "Text", "ИНН 7701304585"),
            block(1, "Text", "ещё 7701304585"),
        ];
        assert_eq!(unique_block_for_value(&blocks, "7701304585"), None);
        assert_eq!(unique_block_for_value(&blocks, "ИНН"), Some(0));
    }
}
