//! Quality checks and the optional detail pass for structured documents.
//!
//! This module is pure Rust: parsing, validation, fusion and report types have
//! no dependency on the OCR engine, PDF renderer or UI. The app crate feeds
//! parsed layout blocks in and receives checks, fused values and a report.

pub mod checks;
pub mod date;
pub mod fields;
pub mod inn;
pub mod money;
pub mod report;

pub use checks::{analyze_table, run_checks};
pub use date::{dates_equal, find_date, parse_date};
pub use fields::{extract_fields, normalize_field, ExtractedFields, FieldHit, FieldKind};
pub use inn::{inn_valid, kpp_valid, normalize_tax_id};
pub use money::{
    format_money, format_quantity, parse_money_kopecks, parse_quantity_milli,
    parse_rate_hundredths, quantity_variants, Quantity,
};
pub use report::{
    CheckStatus, Confidence, DetailReport, FieldCandidate, FieldReport, PageQualityStats,
    QualityCheck, QualityReport, QualityStatus, QualitySummary, RegionReport, QUALITY_JSON_SCHEMA,
};
