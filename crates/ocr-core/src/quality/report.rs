//! `ocr-quality/v1` report types and rendering.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub const QUALITY_JSON_SCHEMA: &str = "ocr-quality/v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Confidence {
    High,
    #[default]
    Medium,
    Low,
}

impl Confidence {
    pub fn as_str(self) -> &'static str {
        match self {
            Confidence::High => "high",
            Confidence::Medium => "medium",
            Confidence::Low => "low",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Pass,
    Warn,
    Fail,
    Skip,
}

impl CheckStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            CheckStatus::Pass => "pass",
            CheckStatus::Warn => "warn",
            CheckStatus::Fail => "fail",
            CheckStatus::Skip => "skip",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QualityStatus {
    #[default]
    Pass,
    Warn,
    Fail,
}

impl QualityStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            QualityStatus::Pass => "pass",
            QualityStatus::Warn => "warn",
            QualityStatus::Fail => "fail",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QualityCheck {
    pub id: String,
    pub status: CheckStatus,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldCandidate {
    pub value: String,
    /// Effective resolution: page DPI for PDF first/detail passes, multiplier
    /// for image sources. `0` means the base first pass.
    pub scale: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid: Option<bool>,
    /// `base` or `detail`.
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldReport {
    pub value: String,
    pub confidence: Confidence,
    pub votes: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid: Option<bool>,
    pub page: u32,
    /// First-pass value when fusion changed it (kept for audit).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<FieldCandidate>,
}

/// Shape of one table candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableCandidateSummary {
    pub scale: u32,
    pub source: String,
    pub rows: usize,
    pub columns: usize,
    pub cells: usize,
}

/// One table's fusion result, with the original and fused HTML for audit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableReport {
    pub page: u32,
    pub bbox: [u32; 4],
    pub confidence: Confidence,
    pub applied: bool,
    #[serde(default)]
    pub votes: u32,
    #[serde(default)]
    pub cells_changed: usize,
    #[serde(default)]
    pub arithmetic_pass: bool,
    pub original: String,
    pub fused: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<TableCandidateSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegionReport {
    pub page: u32,
    pub kind: String,
    pub bbox: [u32; 4],
}

/// One page considered by the coverage pass.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoveragePassPage {
    pub page: u32,
    /// Actionable signal(s) that triggered the retry.
    pub reason: String,
    pub old_coverage: f64,
    pub new_coverage: f64,
    pub old_rows: usize,
    pub new_rows: usize,
    pub old_totals: bool,
    pub new_totals: bool,
    /// Whether the retried page replaced the first-pass content.
    pub applied: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recovered_fields: Vec<String>,
}

/// One targeted table crop considered after a rejected full-page retry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TargetedTableReport {
    pub page: u32,
    /// Stable table block id (`p1-37`) from the completeness warning.
    pub table: String,
    pub bbox: [u32; 4],
    /// `rows`, `totals` or `rows+totals`.
    pub kind: String,
    /// Horizontal bands OCR'd for this table.
    pub bands: usize,
    pub requests: u32,
    pub old_rows: usize,
    pub new_rows: usize,
    pub old_totals: bool,
    pub new_totals: bool,
    pub applied: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Full-page retry stage: trigger, comparison and applied replacements.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CoveragePassReport {
    pub enabled: bool,
    pub mode: String,
    #[serde(default)]
    pub pages: Vec<CoveragePassPage>,
    #[serde(default)]
    pub targeted: Vec<TargetedTableReport>,
    #[serde(default)]
    pub requests: u32,
    #[serde(default)]
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetailReport {
    pub enabled: bool,
    pub mode: String,
    #[serde(default)]
    pub scales: Vec<u32>,
    #[serde(default)]
    pub base_scale: u32,
    #[serde(default)]
    pub regions: Vec<RegionReport>,
    #[serde(default)]
    pub requests: u32,
    #[serde(default)]
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageQualityStats {
    pub page: u32,
    pub table_blocks: usize,
    pub table_cells: usize,
    pub fields: usize,
}

/// One uncovered ink region on a page, in page pixels.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UncoveredRegion {
    pub bbox: [u32; 4],
    /// Fraction of the full page area covered by this component's ink.
    pub ink_fraction: f64,
}

/// Completeness evidence for one page.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompletenessPage {
    pub page: u32,
    pub ink_fraction: f64,
    pub covered_ink_fraction: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uncovered_regions: Vec<UncoveredRegion>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub text_density_warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_health: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub table_issues: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_fields: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage_image: Option<String>,
}

impl CompletenessPage {
    pub fn status(&self) -> QualityStatus {
        if self.ink_fraction > 0.0 && self.covered_ink_fraction < 0.80 {
            return QualityStatus::Fail;
        }
        if self
            .model_health
            .iter()
            .any(|health| health.starts_with("fail:"))
            || self
                .table_issues
                .iter()
                .any(|issue| issue.starts_with("fail:"))
        {
            return QualityStatus::Fail;
        }
        // Tuned on the corpus: stamps, signatures and printed form rules
        // legitimately leave ink outside text blocks. 0.85 keeps the target
        // pass while still warning when a page loses substantial text.
        if self.covered_ink_fraction < 0.85
            || !self.text_density_warnings.is_empty()
            || !self.model_health.is_empty()
            || !self.table_issues.is_empty()
            || !self.missing_fields.is_empty()
        {
            return QualityStatus::Warn;
        }
        QualityStatus::Pass
    }
}

/// Document-level completeness block.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompletenessReport {
    pub status: QualityStatus,
    #[serde(default)]
    pub pages: Vec<CompletenessPage>,
    #[serde(default)]
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct QualityReport {
    pub schema: String,
    pub source: String,
    pub generated_at: String,
    pub detail_pass: DetailReport,
    #[serde(default)]
    pub pages: Vec<PageQualityStats>,
    #[serde(default)]
    pub fields: BTreeMap<String, FieldReport>,
    #[serde(default)]
    pub tables: Vec<TableReport>,
    #[serde(default)]
    pub checks: Vec<QualityCheck>,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub completeness: Option<CompletenessReport>,
    #[serde(default)]
    pub coverage_pass: Option<CoveragePassReport>,
}

impl Serialize for QualityReport {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("QualityReport", 12)?;
        state.serialize_field("schema", &self.schema)?;
        state.serialize_field("source", &self.source)?;
        state.serialize_field("generated_at", &self.generated_at)?;
        // Computed, never stored: the report file carries the same status as
        // `_meta.json` and cannot drift from the checks it summarizes.
        state.serialize_field("status", &self.status())?;
        state.serialize_field("detail_pass", &self.detail_pass)?;
        if !self.pages.is_empty() {
            state.serialize_field("pages", &self.pages)?;
        }
        state.serialize_field("fields", &self.fields)?;
        if !self.tables.is_empty() {
            state.serialize_field("tables", &self.tables)?;
        }
        state.serialize_field("checks", &self.checks)?;
        state.serialize_field("warnings", &self.warnings)?;
        if let Some(completeness) = &self.completeness {
            state.serialize_field("completeness", completeness)?;
        }
        if let Some(coverage_pass) = &self.coverage_pass {
            state.serialize_field("coverage_pass", coverage_pass)?;
        }
        state.end()
    }
}

impl QualityReport {
    pub fn new(
        source: impl Into<String>,
        generated_at: impl Into<String>,
        detail: DetailReport,
    ) -> Self {
        Self {
            schema: QUALITY_JSON_SCHEMA.to_string(),
            source: source.into(),
            generated_at: generated_at.into(),
            detail_pass: detail,
            pages: Vec::new(),
            fields: BTreeMap::new(),
            tables: Vec::new(),
            checks: Vec::new(),
            warnings: Vec::new(),
            completeness: None,
            coverage_pass: None,
        }
    }

    pub fn status(&self) -> QualityStatus {
        if self
            .checks
            .iter()
            .any(|check| check.status == CheckStatus::Fail)
            || self
                .completeness
                .as_ref()
                .map(|completeness| completeness.status == QualityStatus::Fail)
                .unwrap_or(false)
        {
            QualityStatus::Fail
        } else if !self.warnings.is_empty()
            || self
                .checks
                .iter()
                .any(|check| matches!(check.status, CheckStatus::Warn | CheckStatus::Skip))
            || self
                .completeness
                .as_ref()
                .map(|completeness| completeness.status == QualityStatus::Warn)
                .unwrap_or(false)
        {
            QualityStatus::Warn
        } else {
            QualityStatus::Pass
        }
    }

    pub fn summary(&self, report_path: Option<String>) -> QualitySummary {
        let completeness = self.completeness.as_ref();
        let coverage = completeness.map(|completeness| {
            completeness
                .pages
                .iter()
                .filter(|page| page.ink_fraction > 0.0)
                .map(|page| page.covered_ink_fraction)
                .fold(1.0f64, f64::min)
        });
        let regions = completeness
            .map(|completeness| {
                completeness
                    .pages
                    .iter()
                    .map(|page| page.uncovered_regions.len())
                    .sum()
            })
            .unwrap_or(0);
        let coverage_pass = self
            .coverage_pass
            .as_ref()
            .map(|report| report.pages.iter().filter(|page| page.applied).count())
            .unwrap_or(0);
        let targeted_tables = self
            .coverage_pass
            .as_ref()
            .map(|report| report.targeted.iter().filter(|table| table.applied).count())
            .unwrap_or(0);
        QualitySummary {
            status: self.status(),
            warnings: self.warnings.len(),
            report: report_path,
            coverage,
            regions,
            coverage_pass,
            targeted_tables,
        }
    }

    /// Short optional block appended to Markdown when `--quality-report=md|all`.
    pub fn to_markdown(&self) -> String {
        let mut out = String::from("\n## ПРОВЕРКИ\n\n");
        out.push_str(&format!(
            "Статус: **{}**\n\n",
            self.status().as_str().to_uppercase()
        ));
        if self.checks.is_empty() {
            out.push_str("- Проверки не нашли числовых полей для сверки.\n");
        } else {
            for check in &self.checks {
                out.push_str(&format!(
                    "- {} `{}` — {}\n",
                    check.status.as_str().to_uppercase(),
                    check.id,
                    check.detail
                ));
            }
        }
        if !self.warnings.is_empty() {
            out.push_str("\nПредупреждения:\n\n");
            for warning in &self.warnings {
                out.push_str(&format!("- {warning}\n"));
            }
        }
        out
    }

    /// Short optional block appended to HTML when `--quality-report=md|all`.
    pub fn to_html(&self) -> String {
        let mut out = String::from("<section class=\"ocr-quality\"><h2>ПРОВЕРКИ</h2><p>");
        out.push_str(&format!(
            "Статус: <b>{}</b>",
            self.status().as_str().to_uppercase()
        ));
        out.push_str("</p><ul>");
        if self.checks.is_empty() {
            out.push_str("<li>Проверки не нашли числовых полей для сверки.</li>");
        } else {
            for check in &self.checks {
                out.push_str(&format!(
                    "<li>{} <code>{}</code> — {}</li>",
                    crate::html::escape_html(check.status.as_str()),
                    crate::html::escape_html(&check.id),
                    crate::html::escape_html(&check.detail)
                ));
            }
        }
        out.push_str("</ul>");
        if !self.warnings.is_empty() {
            out.push_str("<p>Предупреждения:</p><ul>");
            for warning in &self.warnings {
                out.push_str(&format!("<li>{}</li>", crate::html::escape_html(warning)));
            }
            out.push_str("</ul>");
        }
        out.push_str("</section>");
        out
    }
}

/// Compact block written into `<stem>_meta.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QualitySummary {
    pub status: QualityStatus,
    pub warnings: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<String>,
    /// Worst page coverage when completeness ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<f64>,
    /// Total uncovered regions across pages.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub regions: usize,
    /// Pages actually replaced by the coverage pass.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub coverage_pass: usize,
    /// Tables actually merged by targeted crops.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub targeted_tables: usize,
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> QualityReport {
        let mut report = QualityReport::new(
            "invoice.pdf",
            "2026-12-01T00:00:00.000Z",
            DetailReport {
                enabled: true,
                mode: "auto".to_string(),
                ..DetailReport::default()
            },
        );
        report.fields.insert(
            "seller_inn".to_string(),
            FieldReport {
                value: "7701304585".to_string(),
                confidence: Confidence::High,
                votes: 3,
                valid: Some(true),
                page: 1,
                original: None,
                candidates: vec![FieldCandidate {
                    value: "7701304585".to_string(),
                    scale: 0,
                    valid: Some(true),
                    source: "base".to_string(),
                }],
            },
        );
        report.checks.push(QualityCheck {
            id: "inn_seller".to_string(),
            status: CheckStatus::Pass,
            detail: "checksum ok".to_string(),
        });
        report
    }

    #[test]
    fn status_reflects_failed_checks_and_warnings() {
        let mut report = sample();
        assert_eq!(report.status(), QualityStatus::Pass);
        report.warnings.push("something".to_string());
        assert_eq!(report.status(), QualityStatus::Warn);
        report.checks[0].status = CheckStatus::Fail;
        assert_eq!(report.status(), QualityStatus::Fail);

        let summary = report.summary(Some("x_quality.json".to_string()));
        assert_eq!(summary.status, QualityStatus::Fail);
        assert_eq!(summary.warnings, 1);
    }

    #[test]
    fn markdown_and_html_list_checks() {
        let report = sample();
        let markdown = report.to_markdown();
        assert!(markdown.contains("## ПРОВЕРКИ"));
        assert!(markdown.contains("PASS `inn_seller` — checksum ok"));
        let html = report.to_html();
        assert!(html.contains("ocr-quality"));
        assert!(html.contains("<code>inn_seller</code>"));
    }

    #[test]
    fn json_uses_the_stable_schema_and_omits_empty_candidates() {
        let report = sample();
        let value = serde_json::to_value(&report).unwrap();
        assert_eq!(value["schema"], QUALITY_JSON_SCHEMA);
        assert_eq!(value["status"], "pass");
        assert_eq!(value["fields"]["seller_inn"]["valid"], true);
        assert_eq!(value["fields"]["seller_inn"]["confidence"], "high");
        assert_eq!(value["detail_pass"]["mode"], "auto");
        assert_eq!(value["checks"][0]["status"], "pass");
    }

    #[test]
    fn completeness_contributes_status_and_meta_coverage() {
        let mut report = sample();
        report.completeness = Some(CompletenessReport {
            status: QualityStatus::Warn,
            pages: vec![CompletenessPage {
                page: 1,
                ink_fraction: 0.08,
                covered_ink_fraction: 0.973,
                uncovered_regions: vec![UncoveredRegion {
                    bbox: [120, 2100, 420, 2240],
                    ink_fraction: 0.006,
                }],
                text_density_warnings: Vec::new(),
                model_health: Vec::new(),
                table_issues: Vec::new(),
                missing_fields: Vec::new(),
                coverage_image: Some("doc_quality_cover_p1.png".to_string()),
            }],
            reasons: vec!["coverage 97.3%".to_string()],
        });
        assert_eq!(report.status(), QualityStatus::Warn);
        let summary = report.summary(Some("doc_quality.json".to_string()));
        assert_eq!(summary.coverage, Some(0.973));
        assert_eq!(summary.regions, 1);
        let value = serde_json::to_value(&report).unwrap();
        assert_eq!(value["completeness"]["status"], "warn");
        assert_eq!(value["status"], "warn");
    }

    #[test]
    fn coverage_pass_is_serialized_and_counted_in_the_summary() {
        let mut report = sample();
        report.coverage_pass = Some(CoveragePassReport {
            enabled: true,
            mode: "auto".to_string(),
            pages: vec![CoveragePassPage {
                page: 1,
                reason: "coverage 20.5%".to_string(),
                old_coverage: 0.205,
                new_coverage: 0.98,
                old_rows: 0,
                new_rows: 7,
                old_totals: false,
                new_totals: true,
                applied: true,
                recovered_fields: vec!["buyer_inn".to_string()],
            }],
            targeted: vec![TargetedTableReport {
                page: 1,
                table: "p1-37".to_string(),
                bbox: [61, 390, 2142, 1425],
                kind: "rows".to_string(),
                bands: 3,
                requests: 3,
                old_rows: 13,
                new_rows: 17,
                old_totals: false,
                new_totals: true,
                applied: true,
                warnings: Vec::new(),
            }],
            requests: 1,
            elapsed_ms: 12,
            warnings: Vec::new(),
            skipped: Vec::new(),
        });
        let value = serde_json::to_value(&report).unwrap();
        assert_eq!(value["coverage_pass"]["enabled"], true);
        assert_eq!(value["coverage_pass"]["pages"][0]["applied"], true);
        assert_eq!(value["coverage_pass"]["targeted"][0]["applied"], true);
        assert_eq!(report.summary(None).coverage_pass, 1);
        assert_eq!(report.summary(None).targeted_tables, 1);
        assert_eq!(report.status(), QualityStatus::Pass);
    }

    #[test]
    fn serialized_status_follows_checks_and_warnings() {
        let mut report = sample();
        report.warnings.push("review".to_string());
        assert_eq!(serde_json::to_value(&report).unwrap()["status"], "warn");
        report.checks[0].status = CheckStatus::Fail;
        assert_eq!(serde_json::to_value(&report).unwrap()["status"], "fail");
    }
}
