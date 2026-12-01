//! Choose the table and header regions for the multi-scale detail pass.

use crate::layout::LayoutBlock;

/// Region kind recorded in the quality report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RegionKind {
    Table,
    Header,
}

impl RegionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            RegionKind::Table => "table",
            RegionKind::Header => "header",
        }
    }
}

/// One crop candidate in page pixels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Region {
    pub kind: RegionKind,
    pub bbox: [u32; 4],
    pub block_indices: Vec<usize>,
}

/// Padding around a region, in percent of the page dimension.
const PADDING_PERCENT: u32 = 3;
/// Header blocks are only considered in the top part of the page.
const HEADER_TOP_PERCENT: u32 = 60;

/// Select table and header regions for one page.
///
/// Tables are clustered when their boxes overlap or are vertically adjacent.
/// The header region uses `Page-Header` blocks or top `Text` blocks containing
/// invoice/requisite keywords; it spans the full page width and is clipped at
/// the first table so the table is not sent twice.
pub fn select_regions(blocks: &[LayoutBlock], width: u32, height: u32) -> Vec<Region> {
    if width == 0 || height == 0 {
        return Vec::new();
    }
    let mut regions = Vec::new();
    let tables = table_regions(blocks, width, height);
    let table_top = tables.iter().map(|region| region.bbox[1]).min();
    if let Some(header) = header_region(blocks, width, height, table_top) {
        regions.push(header);
    }
    regions.extend(tables);
    // Tables are higher priority for the request cap, so keep their order.
    regions.sort_by_key(|region| match region.kind {
        RegionKind::Table => 0,
        RegionKind::Header => 1,
    });
    regions
}

fn table_regions(blocks: &[LayoutBlock], width: u32, height: u32) -> Vec<Region> {
    let mut indices: Vec<usize> = blocks
        .iter()
        .enumerate()
        .filter(|(_, block)| block.label.eq_ignore_ascii_case("table"))
        .map(|(index, _)| index)
        .collect();
    indices.sort_by_key(|index| blocks[*index].bbox[1]);

    let mut clusters: Vec<Vec<usize>> = Vec::new();
    for index in indices {
        let bbox = blocks[index].bbox;
        let mut merged = false;
        for cluster in clusters.iter_mut().rev() {
            let union = union_bbox(cluster.iter().map(|i| blocks[*i].bbox));
            if adjacent(union, bbox, height) {
                cluster.push(index);
                merged = true;
                break;
            }
        }
        if !merged {
            clusters.push(vec![index]);
        }
    }

    clusters
        .into_iter()
        .map(|cluster| {
            let mut bbox = union_bbox(cluster.iter().map(|index| blocks[*index].bbox));
            bbox = pad_bbox(bbox, width, height);
            Region {
                kind: RegionKind::Table,
                bbox,
                block_indices: cluster,
            }
        })
        .collect()
}

fn header_region(
    blocks: &[LayoutBlock],
    width: u32,
    height: u32,
    table_top: Option<u32>,
) -> Option<Region> {
    let mut indices = Vec::new();
    let mut top = u32::MAX;
    let mut bottom = 0u32;
    let limit = height * HEADER_TOP_PERCENT / 100;

    for (index, block) in blocks.iter().enumerate() {
        let page_header = block.label.eq_ignore_ascii_case("page-header");
        let keyword = block.label.eq_ignore_ascii_case("text")
            && block.bbox[1] <= limit
            && is_header_keyword(&block.text);
        if page_header || keyword {
            indices.push(index);
            top = top.min(block.bbox[1]);
            bottom = bottom.max(block.bbox[3]);
        }
    }
    if indices.is_empty() {
        return None;
    }

    let padding_y = (height * PADDING_PERCENT / 100).max(2);
    let mut y0 = top.saturating_sub(padding_y);
    let mut y1 = (bottom + padding_y).min(height);
    if let Some(table_top) = table_top {
        if y1 > table_top {
            y1 = table_top;
        }
    }
    if y1.saturating_sub(y0) < height / 50 {
        return None;
    }
    y0 = y0.min(y1.saturating_sub(1));
    Some(Region {
        kind: RegionKind::Header,
        bbox: [0, y0, width, y1],
        block_indices: indices,
    })
}

fn is_header_keyword(text: &str) -> bool {
    let lower = text.to_lowercase();
    [
        "инн",
        "кпп",
        "продавец",
        "покупатель",
        "счет-фактура",
        "счёт-фактура",
        "упд",
        "валюта",
        "грузоотправитель",
        "грузополучатель",
        "основание",
    ]
    .iter()
    .any(|keyword| lower.contains(keyword))
}

fn adjacent(left: [u32; 4], right: [u32; 4], page_height: u32) -> bool {
    let overlap_x = left[0].max(right[0]) < left[2].min(right[2]);
    if !overlap_x {
        return false;
    }
    let vertical_gap = if left[3] < right[1] {
        right[1] - left[3]
    } else if right[3] < left[1] {
        left[1] - right[3]
    } else {
        0
    };
    vertical_gap <= (page_height * 2 / 100).max(8)
}

fn union_bbox(mut boxes: impl Iterator<Item = [u32; 4]>) -> [u32; 4] {
    let Some(first) = boxes.next() else {
        return [0, 0, 0, 0];
    };
    boxes.fold(first, |acc, bbox| {
        [
            acc[0].min(bbox[0]),
            acc[1].min(bbox[1]),
            acc[2].max(bbox[2]),
            acc[3].max(bbox[3]),
        ]
    })
}

fn pad_bbox(bbox: [u32; 4], width: u32, height: u32) -> [u32; 4] {
    let pad_x = width * PADDING_PERCENT / 100;
    let pad_y = height * PADDING_PERCENT / 100;
    [
        bbox[0].saturating_sub(pad_x),
        bbox[1].saturating_sub(pad_y),
        bbox[2].saturating_add(pad_x).min(width),
        bbox[3].saturating_add(pad_y).min(height),
    ]
}

/// Map a page bbox into a rendered/cropped image's pixel coordinates.
pub fn map_bbox_to_image(
    bbox: [u32; 4],
    page_width: u32,
    page_height: u32,
    image_width: u32,
    image_height: u32,
) -> Option<[u32; 4]> {
    if page_width == 0 || page_height == 0 || image_width == 0 || image_height == 0 {
        return None;
    }
    let scale_x = image_width as f64 / page_width as f64;
    let scale_y = image_height as f64 / page_height as f64;
    let map = |value: u32, scale: f64, limit: u32| -> u32 {
        ((value as f64 * scale).round() as u32).min(limit)
    };
    let x0 = map(bbox[0], scale_x, image_width);
    let y0 = map(bbox[1], scale_y, image_height);
    let x1 = map(bbox[2], scale_x, image_width);
    let y1 = map(bbox[3], scale_y, image_height);
    if x1.saturating_sub(x0) < 8 || y1.saturating_sub(y0) < 8 {
        None
    } else {
        Some([x0, y0, x1, y1])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(label: &str, bbox: [u32; 4], text: &str) -> LayoutBlock {
        LayoutBlock {
            bbox,
            label: label.to_string(),
            content: format!("<p>{text}</p>"),
            text: text.to_string(),
        }
    }

    const W: u32 = 2000;
    const H: u32 = 2800;

    #[test]
    fn finds_table_and_header_and_pads_clamps() {
        let blocks = vec![
            block(
                "Text",
                [100, 60, 900, 100],
                "Счет-фактура № 47 от 30.09.2026",
            ),
            block("Text", [100, 110, 900, 150], "Продавец: ООО \"Ромашка\""),
            block(
                "Text",
                [100, 160, 900, 200],
                "ИНН/КПП продавца 7701304585/771701001",
            ),
            block("Table", [80, 600, 1900, 1600], "table"),
            block("Text", [100, 2000, 900, 2050], "ИНН в нижнем блоке"),
        ];
        let regions = select_regions(&blocks, W, H);
        let table = regions
            .iter()
            .find(|region| region.kind == RegionKind::Table)
            .unwrap();
        assert_eq!(table.block_indices, vec![3]);
        assert_eq!(table.bbox[0], 20); // 3% of 2000
        assert_eq!(table.bbox[1], 516); // 3% of 2800
        assert_eq!(table.bbox[2], 1960);
        assert_eq!(table.bbox[3], 1684);

        let header = regions
            .iter()
            .find(|region| region.kind == RegionKind::Header)
            .unwrap();
        assert_eq!(header.bbox[0], 0);
        assert_eq!(header.bbox[2], W);
        assert_eq!(header.bbox[1], 0);
        assert_eq!(header.bbox[3], 284, "last keyword plus 3% padding");
        assert!(header.bbox[3] < 600, "the header must stop above the table");
        assert!(header.block_indices.contains(&2));
        assert!(!header.block_indices.contains(&4), "footer keyword ignored");
    }

    #[test]
    fn adjacent_tables_merge_and_distant_tables_stay_separate() {
        let blocks = vec![
            block("Table", [100, 400, 1800, 700], "a"),
            block("Table", [100, 705, 1800, 1000], "b"),
            block("Table", [100, 1800, 1800, 2100], "c"),
        ];
        let regions = select_regions(&blocks, W, H);
        let tables: Vec<_> = regions
            .iter()
            .filter(|region| region.kind == RegionKind::Table)
            .collect();
        assert_eq!(tables.len(), 2);
        assert_eq!(tables[0].block_indices, vec![0, 1]);
        assert_eq!(tables[1].block_indices, vec![2]);
    }

    #[test]
    fn side_by_side_tables_are_not_merged() {
        let blocks = vec![
            block("Table", [50, 500, 950, 900], "left"),
            block("Table", [1050, 500, 1950, 900], "right"),
        ];
        let regions = select_regions(&blocks, W, H);
        let tables: Vec<_> = regions
            .iter()
            .filter(|region| region.kind == RegionKind::Table)
            .collect();
        assert_eq!(tables.len(), 2);
    }

    #[test]
    fn blank_or_text_only_page_has_no_regions() {
        let blocks = vec![
            block("Text", [100, 100, 900, 200], "Договор оказания услуг"),
            block("Text", [100, 300, 900, 400], "Просто текст без реквизитов"),
        ];
        assert!(select_regions(&blocks, W, H).is_empty());
        assert!(select_regions(&[], W, H).is_empty());
    }

    #[test]
    fn page_header_label_creates_a_header_region() {
        let blocks = vec![
            block("Page-Header", [100, 50, 1900, 150], "Организация"),
            block("Text", [100, 200, 900, 240], "some text"),
        ];
        let regions = select_regions(&blocks, W, H);
        let header = regions
            .iter()
            .find(|region| region.kind == RegionKind::Header)
            .unwrap();
        assert_eq!(header.bbox[3], 234); // 150 + 3% padding
    }

    #[test]
    fn bbox_mapping_handles_downscaling_and_rejects_tiny_crops() {
        assert_eq!(
            map_bbox_to_image([100, 200, 500, 600], 1000, 2000, 500, 1000),
            Some([50, 100, 250, 300])
        );
        assert_eq!(
            map_bbox_to_image([100, 200, 102, 202], 1000, 2000, 500, 1000),
            None
        );
    }
}
