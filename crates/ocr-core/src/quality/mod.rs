//! Quality checks and the optional detail pass for structured documents.
//!
//! This module is pure Rust: parsing, validation, fusion and report types have
//! no dependency on the OCR engine, PDF renderer or UI. The app crate feeds
//! parsed layout blocks in and receives checks, fused values and a report.

pub mod checks;
pub mod date;
pub mod fields;
pub mod fuse;
pub mod inn;
pub mod money;
pub mod otsu;
pub mod regions;
pub mod report;

pub use checks::{analyze_table, detect_table_columns, run_checks, TableColumns};
pub use date::{dates_equal, find_date, parse_date};
pub use fields::{extract_fields, normalize_field, ExtractedFields, FieldHit, FieldKind};
pub use fuse::{
    fuse_extracted_fields, fuse_fields, fuse_tables, FieldCandidateEntry, FusedField, FusedTable,
    TableCandidate,
};
pub use inn::{inn_valid, kpp_valid, normalize_tax_id};
pub use money::{
    format_money, format_quantity, has_more_than_two_decimals, parse_money_kopecks,
    parse_price_ten_thousandths, parse_quantity_milli, parse_quantity_ten_thousandths,
    parse_rate_hundredths, quantity_variants, Quantity,
};
pub use otsu::otsu_threshold;
pub use regions::{map_bbox_to_image, select_regions, Region, RegionKind};
pub use report::{
    CheckStatus, CompletenessPage, CompletenessReport, Confidence, CoveragePassPage,
    CoveragePassReport, DetailReport, FieldCandidate, FieldReport, PageQualityStats, QualityCheck,
    QualityReport, QualityStatus, QualitySummary, RegionReport, TableCandidateSummary, TableReport,
    TargetedTableReport, UncoveredRegion, QUALITY_JSON_SCHEMA,
};
