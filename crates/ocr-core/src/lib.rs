//! Shared building blocks for `ocr-tool`.
//!
//! This crate intentionally has no dependency on the OCR engine, PDF renderer or
//! any UI toolkit so it can be unit-tested quickly and reused everywhere.

pub mod config;
pub mod html;
pub mod json;
pub mod layout;
pub mod meta;
pub mod naming;
pub mod pages;
pub mod process;
pub mod progress;
pub mod prompt;
pub mod quality;
pub mod rotation;
pub mod table;

pub use config::{
    app_data_dir, default_model_dir, default_runtime_dir, discover_model_paths, model_dir_source,
    parse_detail_scales, platform_tag, resolve_model_dir, runtime_dir_names, BlockExtraction,
    CoveragePass, DetailApply, DetailOnCpu, DetailPass, Device, FailOnQuality, ModelPaths,
    OutputFormat, QualityReportMode, QualitySettings, DEFAULT_MMPROJ_FILE, DEFAULT_MODEL_FILE,
    DEFAULT_MODEL_SUBDIR, LLAMA_ENV, MODEL_ENV, PDFIUM_ENV, RUNTIME_TAG,
};
pub use html::{
    clean_model_html, page_to_markdown, render_html_document, render_markdown_document,
    sanitize_fragment,
};
pub use json::{ChandraAssets, ChandraChunk, ChandraDocument, ChandraPage, CHANDRA_JSON_SCHEMA};
pub use layout::{html_to_text, parse_bbox_attr, parse_layout_blocks, scale_bbox, LayoutBlock};
pub use meta::{now_rfc3339, unix_timestamp_ms, DocumentMeta, JobMeta};
pub use naming::{sanitize_label, stem_of, OutputAllocator};
pub use pages::{parse_page_selection, validate_page_spec};
pub use process::hide_console;
pub use progress::{LogLevel, ProgressEvent};
pub use prompt::OCR_LAYOUT_PROMPT;
pub use quality::{
    analyze_table, dates_equal, detect_table_columns, extract_fields, find_date, format_money,
    format_quantity, fuse_extracted_fields, fuse_fields, fuse_tables, has_more_than_two_decimals,
    inn_valid, kpp_valid, map_bbox_to_image, normalize_field, normalize_tax_id, otsu_threshold,
    parse_date, parse_money_kopecks, parse_price_ten_thousandths, parse_quantity_milli,
    parse_quantity_ten_thousandths, parse_rate_hundredths, quantity_variants, run_checks,
    select_regions, CheckStatus, CompletenessPage, CompletenessReport, Confidence,
    CoveragePassPage, CoveragePassReport, DetailReport, ExtractedFields, FieldCandidate,
    FieldCandidateEntry, FieldHit, FieldKind, FieldReport, FusedField, FusedTable,
    PageQualityStats, QualityCheck, QualityReport, QualityStatus, QualitySummary, Quantity, Region,
    RegionKind, RegionReport, TableCandidate, TableCandidateSummary, TableColumns, TableReport,
    TargetedTableReport, UncoveredRegion, QUALITY_JSON_SCHEMA,
};
pub use rotation::Rotation;
pub use table::{html_table_grid, normalize_cell_text, table_to_csv, TableCell, TableGrid};
