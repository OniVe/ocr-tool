//! Document-level quality analysis and report assembly.
//!
//! Stage 1a runs on the first OCR pass only: parse the existing layout blocks,
//! extract header fields, validate INN/KPP, check table arithmetic and write the
//! `ocr-quality/v1` report. No extra OCR requests are made here.

use std::collections::{BTreeMap, BTreeSet};

use ocr_core::{
    extract_fields, html_table_grid, now_rfc3339, parse_layout_blocks, run_checks, CheckStatus,
    Confidence, DetailPass, DetailReport, FieldCandidate, FieldKind, FieldReport, LayoutBlock,
    PageQualityStats, QualityReport, QualitySettings, QualitySummary, TableGrid,
};

/// One page's parsed first-pass layout.
#[derive(Debug, Clone)]
pub struct PageQualityInput {
    pub page_number: u32,
    pub width: u32,
    pub height: u32,
    pub blocks: Vec<LayoutBlock>,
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
            skipped: if settings.detail_pass.enabled() {
                vec!["detail pass: checks only (multi-scale pass pending)".to_string()]
            } else {
                Vec::new()
            },
        },
    );

    let mut merged_fields: BTreeMap<FieldKind, ocr_core::FieldHit> = BTreeMap::new();
    let mut tables: Vec<TableGrid> = Vec::new();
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
        for block in &page.blocks {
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
                tables.push(grid);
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

    for (kind, hit) in merged_fields {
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
                candidates: vec![FieldCandidate {
                    value: hit.value,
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
    }
}

fn fields_count(page: &PageQualityInput) -> usize {
    extract_fields(&page.blocks).len()
}

/// Parse the layout blocks of already recognized pages.
pub fn page_inputs(pages: &[(Option<u32>, &str, u32, u32)]) -> Vec<PageQualityInput> {
    pages
        .iter()
        .enumerate()
        .map(
            |(index, (page_number, html, width, height))| PageQualityInput {
                page_number: page_number.unwrap_or(index as u32 + 1),
                width: *width,
                height: *height,
                blocks: parse_layout_blocks(html, *width, *height),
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

    fn sample_pages() -> Vec<PageQualityInput> {
        vec![PageQualityInput {
            page_number: 1,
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
        assert!(!quality.report.detail_pass.skipped.is_empty());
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
    fn ambiguous_values_are_not_mapped_to_one_block() {
        let blocks = vec![
            block(0, "Text", "ИНН 7701304585"),
            block(1, "Text", "ещё 7701304585"),
        ];
        assert_eq!(unique_block_for_value(&blocks, "7701304585"), None);
        assert_eq!(unique_block_for_value(&blocks, "ИНН"), Some(0));
    }
}
