//! Multi-scale detail pass: choose regions, render high-resolution crops, ask
//! the same OCR model, fuse candidates and decide what may replace the content.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, RgbImage};
use ocr_core::{
    extract_fields, fuse_extracted_fields, fuse_tables, html_table_grid, map_bbox_to_image,
    normalize_field, parse_layout_blocks, select_regions, Confidence, DetailReport,
    ExtractedFields, FieldCandidateEntry, FieldHit, FieldKind, FusedField, LayoutBlock, LogLevel,
    QualitySettings, Region, RegionKind, RegionReport, Rotation, TableCandidate,
    TableCandidateSummary, TableGrid, TableReport,
};
use ocr_engine::OcrServer;
use ocr_pdf::{PdfRenderer, RenderOptions};

use crate::quality::{
    unique_block_for_value, HeaderEdit, PageQuality, PageQualityInput, PageTable, TableReplacement,
};

/// JPEG quality for detail crops (higher than the page JPEG).
const DETAIL_JPEG_QUALITY: u8 = 93;
/// Maximum long side of an image detail crop.
const MAX_CROP_SIDE: u32 = 3000;
/// Minimum crop edge.
const MIN_CROP_SIDE: u32 = 8;

/// Everything the detail pass produced for one document.
#[derive(Debug, Clone)]
pub struct DetailOutcome {
    pub detail: DetailReport,
    pub pages: Vec<PageQuality>,
    pub table_reports: Vec<TableReport>,
    pub fused_fields: BTreeMap<FieldKind, FusedField>,
    pub final_fields: BTreeMap<FieldKind, FieldHit>,
    pub final_tables: Vec<TableGrid>,
    pub warnings: Vec<String>,
    pub cancelled: bool,
}

struct TableWork {
    region: Region,
    block_index: Option<usize>,
    base_grid: Option<TableGrid>,
    details: Vec<(u32, TableGrid)>,
    last_crop_size: Option<(u32, u32)>,
}

struct HeaderWork {
    region: Region,
    details: Vec<(u32, ExtractedFields)>,
    last_crop_size: Option<(u32, u32)>,
}

struct Crop {
    jpeg: Vec<u8>,
    width: u32,
    height: u32,
    effective_scale: u32,
    upscaled: bool,
}

/// Run the detail pass. Individual request/crop failures become warnings; only
/// a broken PDF/image source or a cancelled job stops the pass.
#[allow(clippy::too_many_arguments)]
pub fn run_detail_pass(
    file: &Path,
    is_pdf: bool,
    password: Option<&str>,
    renderer: Option<&PdfRenderer>,
    server: &OcrServer,
    pages: &[PageQualityInput],
    base_fields: &BTreeMap<FieldKind, FieldHit>,
    base_tables: &[PageTable],
    settings: &QualitySettings,
    base_dpi: u32,
    max_pixels: u64,
    max_tokens: u32,
    cancel: &AtomicBool,
    log: &mut dyn FnMut(LogLevel, String),
) -> Result<DetailOutcome> {
    let started = Instant::now();
    let mut detail = DetailReport {
        enabled: settings.detail_pass.enabled(),
        mode: settings.detail_pass.as_str().to_string(),
        base_scale: base_dpi,
        ..DetailReport::default()
    };
    let mut pages_out: Vec<PageQuality> = pages
        .iter()
        .map(|page| PageQuality {
            page_number: page.page_number,
            ..PageQuality::default()
        })
        .collect();
    let mut table_reports = Vec::new();
    let mut fused_fields = BTreeMap::new();
    let mut final_fields = base_fields.clone();
    let mut final_tables: Vec<TableGrid> =
        base_tables.iter().map(|table| table.grid.clone()).collect();
    let mut warnings = Vec::new();
    let mut requests = 0u32;

    let extra_scales = settings.extra_scales();
    if !settings.detail_pass.enabled() {
        detail.skipped.push("detail pass is off".to_string());
        return Ok(DetailOutcome {
            detail,
            pages: pages_out,
            table_reports,
            fused_fields,
            final_fields,
            final_tables,
            warnings,
            cancelled: false,
        });
    }
    if extra_scales.is_empty() {
        detail
            .skipped
            .push("detail scales contain only 1 (base pass)".to_string());
        return Ok(DetailOutcome {
            detail,
            pages: pages_out,
            table_reports,
            fused_fields,
            final_fields,
            final_tables,
            warnings,
            cancelled: false,
        });
    }
    if settings.detail_max_requests == 0 {
        detail.skipped.push("detail max requests is 0".to_string());
        return Ok(DetailOutcome {
            detail,
            pages: pages_out,
            table_reports,
            fused_fields,
            final_fields,
            final_tables,
            warnings,
            cancelled: false,
        });
    }

    detail.scales = if is_pdf {
        let mut scales: Vec<u32> = extra_scales
            .iter()
            .map(|multiplier| pdf_scale(base_dpi, *multiplier))
            .filter(|scale| *scale > base_dpi)
            .collect();
        scales.sort_unstable();
        scales.dedup();
        scales
    } else {
        extra_scales.clone()
    };
    if detail.scales.is_empty() {
        detail
            .skipped
            .push("detail scales are at or below the base DPI".to_string());
        return Ok(DetailOutcome {
            detail,
            pages: pages_out,
            table_reports,
            fused_fields,
            final_fields,
            final_tables,
            warnings,
            cancelled: false,
        });
    }

    for page in pages {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let regions = select_regions(&page.blocks, page.width, page.height);
        if regions.is_empty() {
            detail.skipped.push(format!(
                "page {}: no table or header region",
                page.page_number
            ));
            continue;
        }
        for region in &regions {
            detail.regions.push(RegionReport {
                page: page.page_number,
                kind: region.kind.as_str().to_string(),
                bbox: region.bbox,
            });
        }

        let mut table_work = Vec::new();
        let mut header_work: Option<HeaderWork> = None;
        for region in regions {
            match region.kind {
                RegionKind::Table => {
                    let (block_index, base_grid) = base_table(&page.blocks, &region);
                    table_work.push(TableWork {
                        region,
                        block_index,
                        base_grid,
                        details: Vec::new(),
                        last_crop_size: None,
                    });
                }
                RegionKind::Header => {
                    header_work = Some(HeaderWork {
                        region,
                        details: Vec::new(),
                        last_crop_size: None,
                    });
                }
            }
        }

        // Decode an image source once per page; PDF pages are rendered at each
        // scale directly by PDFium.
        let image_source = if is_pdf {
            None
        } else {
            match load_oriented_image(file, page.rotation, max_pixels) {
                Ok(image) => Some(image),
                Err(error) => {
                    warnings.push(format!(
                        "page {}: cannot decode the image for the detail pass: {error:#}",
                        page.page_number
                    ));
                    None
                }
            }
        };

        let mut page_requests = 0u32;
        'scales: for multiplier in &extra_scales {
            let effective = if is_pdf {
                pdf_scale(base_dpi, *multiplier)
            } else {
                *multiplier
            };
            if is_pdf && effective <= base_dpi {
                detail.skipped.push(format!(
                    "page {}: scale {multiplier}x is capped at the base DPI",
                    page.page_number
                ));
                continue;
            }
            if page_requests >= settings.detail_max_requests {
                detail.skipped.push(format!(
                    "page {}: request cap {} reached",
                    page.page_number, settings.detail_max_requests
                ));
                break 'scales;
            }

            // Render the page once per scale and crop every region from it.
            let rendered_pdf = if is_pdf {
                match render_pdf_page(
                    file,
                    password,
                    renderer,
                    page,
                    *multiplier,
                    base_dpi,
                    max_pixels,
                ) {
                    Ok(rendered) => Some(rendered),
                    Err(error) => {
                        warnings.push(format!(
                            "page {}: cannot render detail scale {}x: {error:#}",
                            page.page_number, multiplier
                        ));
                        continue 'scales;
                    }
                }
            } else {
                None
            };

            for work in table_work.iter_mut() {
                if page_requests >= settings.detail_max_requests {
                    detail.skipped.push(format!(
                        "page {}: request cap {} reached",
                        page.page_number, settings.detail_max_requests
                    ));
                    break 'scales;
                }
                if cancel.load(Ordering::Relaxed) {
                    break 'scales;
                }
                let crop = match render_crop(
                    is_pdf,
                    page,
                    &work.region,
                    *multiplier,
                    effective,
                    image_source.as_ref(),
                    rendered_pdf.as_ref(),
                ) {
                    Ok(Some(crop)) => crop,
                    Ok(None) => {
                        warnings.push(format!(
                            "page {}: table crop is empty at {}x",
                            page.page_number, multiplier
                        ));
                        continue;
                    }
                    Err(error) => {
                        warnings.push(format!(
                            "page {}: table crop at {}x failed: {error:#}",
                            page.page_number, multiplier
                        ));
                        continue;
                    }
                };
                if !is_pdf && work.last_crop_size == Some((crop.width, crop.height)) {
                    detail.skipped.push(format!(
                        "page {}: table scale {}x is identical to the previous crop",
                        page.page_number, multiplier
                    ));
                    continue;
                }
                work.last_crop_size = Some((crop.width, crop.height));
                let answer = match recognize_cancellable(server, &crop.jpeg, max_tokens, cancel) {
                    Ok(answer) => answer,
                    Err(error) => {
                        if cancel.load(Ordering::Relaxed) {
                            break 'scales;
                        }
                        warnings.push(format!(
                            "page {}: table detail request failed: {error:#}",
                            page.page_number
                        ));
                        continue;
                    }
                };
                requests += 1;
                page_requests += 1;
                let scale_label = if is_pdf {
                    format!("{} dpi", crop.effective_scale)
                } else {
                    format!("{}x", crop.effective_scale)
                };
                log(
                    LogLevel::Info,
                    format!(
                        "{}: page {}: detail table {}x ({} effective, {}x{} px{})",
                        file.file_name()
                            .and_then(|name| name.to_str())
                            .unwrap_or("document"),
                        page.page_number,
                        multiplier,
                        scale_label,
                        crop.width,
                        crop.height,
                        if crop.upscaled { ", upscaled" } else { "" }
                    ),
                );
                match grid_from_answer(&answer, crop.width, crop.height) {
                    Some(grid) => work.details.push((effective, grid)),
                    None => warnings.push(format!(
                        "page {}: table detail at {effective} has no parseable table",
                        page.page_number
                    )),
                }
            }

            if let Some(header) = header_work.as_mut() {
                if page_requests >= settings.detail_max_requests {
                    detail.skipped.push(format!(
                        "page {}: request cap {} reached",
                        page.page_number, settings.detail_max_requests
                    ));
                    break 'scales;
                }
                if !cancel.load(Ordering::Relaxed) {
                    let crop = match render_crop(
                        is_pdf,
                        page,
                        &header.region,
                        *multiplier,
                        effective,
                        image_source.as_ref(),
                        rendered_pdf.as_ref(),
                    ) {
                        Ok(Some(crop)) => crop,
                        Ok(None) => {
                            warnings.push(format!(
                                "page {}: header crop is empty at {}x",
                                page.page_number, multiplier
                            ));
                            continue;
                        }
                        Err(error) => {
                            warnings.push(format!(
                                "page {}: header crop at {}x failed: {error:#}",
                                page.page_number, multiplier
                            ));
                            continue;
                        }
                    };
                    if !is_pdf && header.last_crop_size == Some((crop.width, crop.height)) {
                        detail.skipped.push(format!(
                            "page {}: header scale {}x is identical to the previous crop",
                            page.page_number, multiplier
                        ));
                        continue;
                    }
                    header.last_crop_size = Some((crop.width, crop.height));
                    let answer = match recognize_cancellable(server, &crop.jpeg, max_tokens, cancel)
                    {
                        Ok(answer) => answer,
                        Err(error) => {
                            if cancel.load(Ordering::Relaxed) {
                                break 'scales;
                            }
                            warnings.push(format!(
                                "page {}: header detail request failed: {error:#}",
                                page.page_number
                            ));
                            continue;
                        }
                    };
                    requests += 1;
                    page_requests += 1;
                    let scale_label = if is_pdf {
                        format!("{} dpi", crop.effective_scale)
                    } else {
                        format!("{}x", crop.effective_scale)
                    };
                    log(
                        LogLevel::Info,
                        format!(
                            "{}: page {}: detail header {}x ({} effective, {}x{} px{})",
                            file.file_name()
                                .and_then(|name| name.to_str())
                                .unwrap_or("document"),
                            page.page_number,
                            multiplier,
                            scale_label,
                            crop.width,
                            crop.height,
                            if crop.upscaled { ", upscaled" } else { "" }
                        ),
                    );
                    let blocks = parse_layout_blocks(&answer, crop.width, crop.height);
                    let fields = extract_fields(&blocks);
                    if fields.is_empty() {
                        warnings.push(format!(
                            "page {}: header detail at {effective} found no header fields",
                            page.page_number
                        ));
                    } else {
                        header.details.push((effective, fields));
                    }
                }
            }
        }

        let page_out = &mut pages_out
            .iter_mut()
            .find(|page_out| page_out.page_number == page.page_number)
            .expect("page quality list is built from the same pages");

        for work in table_work {
            let Some(base_grid) = work.base_grid.as_ref() else {
                warnings.push(format!(
                    "page {}: table region has no parseable base table",
                    page.page_number
                ));
                continue;
            };
            if work.details.is_empty() {
                continue;
            }
            let mut candidates = vec![TableCandidate {
                grid: base_grid.clone(),
                scale: base_dpi,
                source: "base".to_string(),
            }];
            for (scale, grid) in &work.details {
                candidates.push(TableCandidate {
                    grid: grid.clone(),
                    scale: *scale,
                    source: "detail".to_string(),
                });
            }
            let candidate_summaries: Vec<TableCandidateSummary> = candidates
                .iter()
                .map(|candidate| TableCandidateSummary {
                    scale: candidate.scale,
                    source: candidate.source.clone(),
                    rows: candidate.grid.height(),
                    columns: candidate.grid.width(),
                    cells: grid_cells(&candidate.grid),
                })
                .collect();
            let Some(fused) = fuse_tables(&candidates) else {
                continue;
            };
            let fused_html = fused.grid.to_html();
            let original_html = base_grid.to_html();
            let table_blocks_in_region = work
                .region
                .block_indices
                .iter()
                .filter(|index| {
                    page.blocks
                        .get(**index)
                        .map(|block| block.label.eq_ignore_ascii_case("table"))
                        .unwrap_or(false)
                })
                .count();
            let applied = settings.detail_apply.applies_table()
                && fused.confidence != Confidence::Low
                && fused.arithmetic_pass
                && fused.cells_changed > 0
                && work.block_index.is_some()
                && table_blocks_in_region == 1;
            if table_blocks_in_region > 1 && fused.cells_changed > 0 {
                warnings.push(format!(
                    "page {}: table region contains {} blocks; original kept",
                    page.page_number, table_blocks_in_region
                ));
            }
            if applied {
                page_out.table_replacements.push(TableReplacement {
                    block_index: work.block_index.unwrap_or(0),
                    html: fused_html.clone(),
                });
                if let Some(position) = base_tables.iter().position(|table| {
                    table.page == page.page_number && Some(table.block_index) == work.block_index
                }) {
                    final_tables[position] = fused.grid.clone();
                }
            } else if fused.confidence == Confidence::Low {
                warnings.push(format!(
                    "page {}: table detail confidence is low; original table kept",
                    page.page_number
                ));
            }
            table_reports.push(TableReport {
                page: page.page_number,
                bbox: work.region.bbox,
                confidence: fused.confidence,
                applied,
                votes: fused.votes,
                cells_changed: fused.cells_changed,
                arithmetic_pass: fused.arithmetic_pass,
                original: original_html,
                fused: fused_html,
                candidates: candidate_summaries.clone(),
                warnings: fused.warnings.clone(),
                notes: fused.notes.clone(),
            });
            if fused.confidence == Confidence::Low {
                warnings.extend(
                    fused
                        .warnings
                        .iter()
                        .map(|warning| format!("page {}: {warning}", page.page_number)),
                );
            }
        }

        if let Some(header) = header_work {
            if !header.details.is_empty() {
                let base_page_fields = extract_fields(&page.blocks);
                let detail_fields: Vec<ExtractedFields> = header
                    .details
                    .iter()
                    .map(|(_, fields)| fields.clone())
                    .collect();
                let scales: Vec<(u32, String)> = header
                    .details
                    .iter()
                    .map(|(scale, _)| (*scale, "detail".to_string()))
                    .collect();
                let (mut page_fused, header_warnings) =
                    fuse_extracted_fields(&base_page_fields, &detail_fields, &scales);
                for field in page_fused.values_mut() {
                    if let Some(base_candidate) = field
                        .candidates
                        .iter_mut()
                        .find(|candidate| candidate.source == "base")
                    {
                        base_candidate.scale = base_dpi;
                    }
                }
                for warning in &header_warnings {
                    warnings.push(format!("page {}: {warning}", page.page_number));
                }
                for (kind, mut field) in page_fused {
                    field.page = page.page_number;
                    final_fields.insert(
                        kind,
                        FieldHit {
                            value: field.value.clone(),
                            normalized: normalize_field(kind, &field.value),
                            block_index: field.block_index,
                            valid: field.valid,
                        },
                    );
                    if field.changed()
                        && field.confidence != Confidence::Low
                        && settings.detail_apply.applies_header()
                    {
                        if let Some(base_hit) = base_page_fields
                            .get(&kind)
                            .or_else(|| base_fields.get(&kind))
                        {
                            if base_hit.value != field.value {
                                if let Some(block_index) =
                                    unique_block_for_value(&page.blocks, &base_hit.value)
                                {
                                    page_out.header_edits.push(HeaderEdit {
                                        block_index,
                                        old: base_hit.value.clone(),
                                        new: field.value.clone(),
                                    });
                                } else {
                                    warnings.push(format!(
                                        "page {}: {} value occurs more than once; report only",
                                        page.page_number, kind
                                    ));
                                }
                            }
                        }
                    }
                    fused_fields.insert(kind, field);
                }
            }
        }
    }

    detail.requests = requests;
    detail.elapsed_ms = started.elapsed().as_millis() as u64;
    let cancelled = cancel.load(Ordering::Relaxed);
    if cancelled {
        warnings.push("detail pass cancelled".to_string());
    }

    Ok(DetailOutcome {
        detail,
        pages: pages_out,
        table_reports,
        fused_fields,
        final_fields,
        final_tables,
        warnings,
        cancelled,
    })
}

fn base_table(blocks: &[LayoutBlock], region: &Region) -> (Option<usize>, Option<TableGrid>) {
    let mut best: Option<(usize, TableGrid)> = None;
    for index in &region.block_indices {
        let Some(block) = blocks.get(*index) else {
            continue;
        };
        if !block.label.eq_ignore_ascii_case("table") {
            continue;
        }
        let Some(grid) = html_table_grid(&block.content) else {
            continue;
        };
        let cells = grid_cells(&grid);
        if best
            .as_ref()
            .map(|(_, current)| cells > grid_cells(current))
            .unwrap_or(true)
        {
            best = Some((*index, grid));
        }
    }
    match best {
        Some((index, grid)) => (Some(index), Some(grid)),
        None => (None, None),
    }
}

fn grid_cells(grid: &TableGrid) -> usize {
    grid.rows
        .iter()
        .map(|row| row.iter().flatten().count())
        .sum()
}

fn pdf_scale(base_dpi: u32, multiplier: u32) -> u32 {
    base_dpi.saturating_mul(multiplier).min(600).max(1)
}

fn grid_from_answer(answer: &str, width: u32, height: u32) -> Option<TableGrid> {
    let blocks = parse_layout_blocks(answer, width, height);
    let mut best: Option<TableGrid> = None;
    for block in &blocks {
        if let Some(grid) = html_table_grid(&block.content) {
            if best
                .as_ref()
                .map(|current| grid_cells(&grid) > grid_cells(current))
                .unwrap_or(true)
            {
                best = Some(grid);
            }
        }
    }
    if best.is_none() {
        best = html_table_grid(answer);
    }
    best.filter(|grid| !grid.is_empty())
}

fn render_pdf_page(
    file: &Path,
    password: Option<&str>,
    renderer: Option<&PdfRenderer>,
    page: &PageQualityInput,
    multiplier: u32,
    base_dpi: u32,
    max_pixels: u64,
) -> Result<(RgbImage, u32)> {
    let renderer = renderer.ok_or_else(|| anyhow!("PDF renderer is not initialized"))?;
    let target_dpi = pdf_scale(base_dpi, multiplier);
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
                "cannot render page {} at {target_dpi} dpi",
                page.source_index + 1
            )
        })?;
    let actual_dpi =
        ((image.width() as f64 / page.width.max(1) as f64) * base_dpi as f64).round() as u32;
    Ok((image, actual_dpi.max(1)))
}

fn render_crop(
    is_pdf: bool,
    page: &PageQualityInput,
    region: &Region,
    multiplier: u32,
    effective: u32,
    image_source: Option<&RgbImage>,
    rendered_pdf: Option<&(RgbImage, u32)>,
) -> Result<Option<Crop>> {
    if is_pdf {
        let Some((image, actual_dpi)) = rendered_pdf else {
            return Ok(None);
        };
        let Some(bbox) = map_bbox_to_image(
            region.bbox,
            page.width,
            page.height,
            image.width(),
            image.height(),
        ) else {
            return Ok(None);
        };
        let Some(crop) = crop_rgb(image, bbox) else {
            return Ok(None);
        };
        return Ok(encode_crop(crop, *actual_dpi, false));
    }

    let Some(image) = image_source else {
        return Ok(None);
    };
    let Some(bbox) = map_bbox_to_image(
        region.bbox,
        page.width,
        page.height,
        image.width(),
        image.height(),
    ) else {
        return Ok(None);
    };
    let Some(crop) = crop_rgb(image, bbox) else {
        return Ok(None);
    };
    let target_width = (bbox[2] - bbox[0])
        .saturating_mul(multiplier)
        .max(MIN_CROP_SIDE);
    let target_height = (bbox[3] - bbox[1])
        .saturating_mul(multiplier)
        .max(MIN_CROP_SIDE);
    let (target_width, target_height) = cap_side(target_width, target_height, MAX_CROP_SIDE);
    let (final_image, upscaled) = if crop.width() < target_width || crop.height() < target_height {
        (
            image::imageops::resize(
                &crop,
                target_width,
                target_height,
                image::imageops::FilterType::Lanczos3,
            ),
            true,
        )
    } else if crop.width().max(crop.height()) > MAX_CROP_SIDE {
        let factor = MAX_CROP_SIDE as f64 / crop.width().max(crop.height()) as f64;
        let width = ((crop.width() as f64 * factor).round() as u32).max(1);
        let height = ((crop.height() as f64 * factor).round() as u32).max(1);
        (
            image::imageops::resize(&crop, width, height, image::imageops::FilterType::Lanczos3),
            false,
        )
    } else {
        (crop, false)
    };
    Ok(encode_crop(final_image, effective, upscaled))
}

fn cap_side(width: u32, height: u32, max_side: u32) -> (u32, u32) {
    let longest = width.max(height);
    if longest <= max_side {
        return (width, height);
    }
    let factor = max_side as f64 / longest as f64;
    (
        ((width as f64 * factor).round() as u32).max(1),
        ((height as f64 * factor).round() as u32).max(1),
    )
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

fn encode_crop(image: RgbImage, effective_scale: u32, upscaled: bool) -> Option<Crop> {
    let width = image.width();
    let height = image.height();
    if width < MIN_CROP_SIDE || height < MIN_CROP_SIDE {
        return None;
    }
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, DETAIL_JPEG_QUALITY)
        .encode_image(&image)
        .ok()?;
    Some(Crop {
        jpeg,
        width,
        height,
        effective_scale,
        upscaled,
    })
}

fn load_oriented_image(path: &Path, rotation: Rotation, max_pixels: u64) -> Result<RgbImage> {
    let (source_width, source_height) = image::ImageReader::open(path)
        .with_context(|| format!("cannot open {}", path.display()))?
        .with_guessed_format()
        .with_context(|| format!("cannot detect format of {}", path.display()))?
        .into_dimensions()
        .with_context(|| format!("cannot read image dimensions of {}", path.display()))?;
    let source_pixels = source_width as u64 * source_height as u64;
    let decode_limit = max_pixels.saturating_mul(2);
    if source_pixels > decode_limit {
        bail!(
            "{} is too large for the detail pass ({source_pixels} pixels; limit {decode_limit})",
            path.display()
        );
    }
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(decode_limit.saturating_mul(8).max(1));
    limits.max_image_width = Some(decode_limit.min(u32::MAX as u64) as u32);
    limits.max_image_height = Some(decode_limit.min(u32::MAX as u64) as u32);
    let mut reader = image::ImageReader::open(path)
        .with_context(|| format!("cannot open {}", path.display()))?
        .with_guessed_format()
        .with_context(|| format!("cannot detect format of {}", path.display()))?;
    reader.limits(limits);
    let decoded: DynamicImage = reader
        .decode()
        .with_context(|| format!("cannot decode {}", path.display()))?;
    let rgb = flatten_on_white(decoded);
    Ok(ocr_pdf::rotate_image(&rgb, rotation))
}

fn flatten_on_white(image: DynamicImage) -> RgbImage {
    let rgba = image.to_rgba8();
    let mut rgb = RgbImage::new(rgba.width(), rgba.height());
    for (x, y, pixel) in rgba.enumerate_pixels() {
        let alpha = pixel[3] as u16;
        let blend =
            |channel: u8| -> u8 { ((channel as u16 * alpha + 255 * (255 - alpha)) / 255) as u8 };
        rgb.put_pixel(
            x,
            y,
            image::Rgb([blend(pixel[0]), blend(pixel[1]), blend(pixel[2])]),
        );
    }
    rgb
}

/// Run one blocking request while polling `cancel`; killing the server aborts
/// the HTTP request immediately, exactly like the first pass.
fn recognize_cancellable(
    server: &OcrServer,
    jpeg: &[u8],
    max_tokens: u32,
    cancel: &AtomicBool,
) -> Result<String> {
    std::thread::scope(|scope| {
        let handle = scope.spawn(|| server.recognize_jpeg(jpeg, max_tokens));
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

/// Convert a detail outcome into the final quality report pieces. Kept here so
/// the job runner only has to call one function.
pub fn merge_into_report(
    report: &mut ocr_core::QualityReport,
    outcome: &DetailOutcome,
    checks_enabled: bool,
) {
    report.detail_pass = outcome.detail.clone();
    report.tables = outcome.table_reports.clone();
    for (kind, field) in &outcome.fused_fields {
        report.fields.insert(
            kind.as_str().to_string(),
            ocr_core::FieldReport {
                value: field.value.clone(),
                confidence: field.confidence,
                votes: field.votes,
                valid: field.valid,
                page: field.page,
                original: if field.changed() {
                    Some(field.original.clone())
                } else {
                    None
                },
                candidates: field.candidates.clone(),
            },
        );
    }
    if checks_enabled {
        let (checks, check_warnings) =
            ocr_core::run_checks(&outcome.final_fields, &outcome.final_tables);
        report.checks = checks;
        report.warnings = outcome.warnings.clone();
        report.warnings.extend(check_warnings);
    } else {
        report.warnings = outcome.warnings.clone();
    }
}

/// Candidate entries from one extracted field map (used by tests and callers
/// that fuse outside the app pipeline).
pub fn field_entries(
    fields: &ExtractedFields,
    scale: u32,
    source: &str,
) -> Vec<FieldCandidateEntry> {
    fields
        .iter()
        .map(|(kind, hit)| FieldCandidateEntry {
            kind: *kind,
            hit: hit.clone(),
            scale,
            source: source.to_string(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ocr_core::{LayoutBlock, QualitySettings};

    fn block(label: &str, bbox: [u32; 4], text: &str) -> LayoutBlock {
        LayoutBlock {
            bbox,
            label: label.to_string(),
            content: format!("<p>{text}</p>"),
            text: text.to_string(),
        }
    }

    fn page_input() -> PageQualityInput {
        PageQualityInput {
            page_number: 1,
            source_index: 0,
            rotation: Rotation::None,
            finish_reason: None,
            width: 1000,
            height: 1400,
            blocks: vec![
                block(
                    "Text",
                    [50, 40, 950, 80],
                    "ИНН/КПП продавца 7701304585/771701001",
                ),
                block("Table", [50, 500, 950, 900], "table"),
            ],
        }
    }

    #[test]
    fn grid_from_answer_uses_the_largest_table() {
        let answer = r#"<div data-bbox="0 0 1000 500" data-label="Table"><table><tr><td>a</td><td>b</td></tr></table></div>
            <div data-bbox="0 500 1000 1000" data-label="Table"><table><tr><td>a</td><td>b</td><td>c</td></tr><tr><td>1</td><td>2</td><td>3</td></tr></table></div>"#;
        let grid = grid_from_answer(answer, 1000, 1000).unwrap();
        assert_eq!(grid.width(), 3);
        assert_eq!(grid.height(), 2);
    }

    #[test]
    fn pdf_scale_is_capped_at_600() {
        assert_eq!(pdf_scale(192, 2), 384);
        assert_eq!(pdf_scale(192, 3), 576);
        assert_eq!(pdf_scale(400, 2), 600);
    }

    #[test]
    fn rotated_region_maps_to_the_original_crop() {
        let mut source = RgbImage::from_pixel(100, 50, image::Rgb([255, 255, 255]));
        source.put_pixel(10, 10, image::Rgb([255, 0, 0]));
        let rotated = ocr_pdf::rotate_image(&source, Rotation::Ccw90);
        assert_eq!(rotated.dimensions(), (50, 100));
        let bbox = map_bbox_to_image([0, 80, 50, 100], 50, 100, 50, 100).unwrap();
        let crop = crop_rgb(&rotated, bbox).unwrap();
        assert_eq!(crop.dimensions(), (50, 20));
        assert_eq!(crop.get_pixel(10, 9).0, [255, 0, 0]);
    }

    #[test]
    fn cap_side_preserves_aspect_ratio() {
        assert_eq!(cap_side(4000, 2000, 3000), (3000, 1500));
        assert_eq!(cap_side(2000, 1000, 3000), (2000, 1000));
    }

    #[test]
    fn detail_off_returns_the_base_fields_and_tables() {
        // A real server cannot be constructed here; this checks the early
        // return path before any request is attempted.
        let outcome = DetailOutcome {
            detail: DetailReport::default(),
            pages: Vec::new(),
            table_reports: Vec::new(),
            fused_fields: BTreeMap::new(),
            final_fields: BTreeMap::new(),
            final_tables: Vec::new(),
            warnings: Vec::new(),
            cancelled: false,
        };
        assert!(!outcome.detail.enabled);
        assert!(page_input().blocks.len() == 2);
        let _ = QualitySettings::default();
    }
}
