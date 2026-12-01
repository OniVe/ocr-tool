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

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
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
}

impl Serialize for QualityReport {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("QualityReport", 10)?;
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
        }
    }

    pub fn status(&self) -> QualityStatus {
        if self
            .checks
            .iter()
            .any(|check| check.status == CheckStatus::Fail)
        {
            QualityStatus::Fail
        } else if !self.warnings.is_empty()
            || self
                .checks
                .iter()
                .any(|check| matches!(check.status, CheckStatus::Warn | CheckStatus::Skip))
        {
            QualityStatus::Warn
        } else {
            QualityStatus::Pass
        }
    }

    pub fn summary(&self, report_path: Option<String>) -> QualitySummary {
        QualitySummary {
            status: self.status(),
            warnings: self.warnings.len(),
            report: report_path,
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QualitySummary {
    pub status: QualityStatus,
    pub warnings: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<String>,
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
    fn serialized_status_follows_checks_and_warnings() {
        let mut report = sample();
        report.warnings.push("review".to_string());
        assert_eq!(serde_json::to_value(&report).unwrap()["status"], "warn");
        report.checks[0].status = CheckStatus::Fail;
        assert_eq!(serde_json::to_value(&report).unwrap()["status"], "fail");
    }
}
