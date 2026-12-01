//! HTML table parsing: rectangular grid extraction and CSV export.
//!
//! `TableGrid` keeps `rowspan`/`colspan` on the origin cell and leaves covered
//! positions as `None`, which is exactly the shape the detail-pass fusion code
//! needs. `table_to_csv` keeps the historical behaviour of emitting an empty
//! field for covered cells.

use crate::html::escape_html;
use crate::layout::{find_tag_end, html_to_text, TagInfo};

/// One parsed table cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableCell {
    pub text: String,
    pub rowspan: u32,
    pub colspan: u32,
    /// Cell came from `<th>`.
    pub header: bool,
}

/// Rectangular table grid. A `None` position is either covered by a span from
/// an earlier origin cell or simply absent (ragged row).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TableGrid {
    pub rows: Vec<Vec<Option<TableCell>>>,
}

impl TableGrid {
    /// Number of columns (the widest row).
    pub fn width(&self) -> usize {
        self.rows.iter().map(Vec::len).max().unwrap_or(0)
    }

    /// Number of visual rows, including rows created by `rowspan`.
    pub fn height(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.iter().all(|row| row.iter().all(Option::is_none))
    }

    /// Cell text at a grid position, or an empty string.
    pub fn cell_text(&self, row: usize, column: usize) -> &str {
        self.rows
            .get(row)
            .and_then(|row| row.get(column))
            .and_then(Option::as_ref)
            .map(|cell| cell.text.as_str())
            .unwrap_or("")
    }

    /// Render the grid back to a standalone HTML table, preserving spans.
    pub fn to_html(&self) -> String {
        let mut out = String::from("<table border=\"1\">");
        for row in &self.rows {
            out.push_str("<tr>");
            for cell in row.iter().flatten() {
                let tag = if cell.header { "th" } else { "td" };
                out.push('<');
                out.push_str(tag);
                if cell.rowspan > 1 {
                    out.push_str(&format!(" rowspan=\"{}\"", cell.rowspan));
                }
                if cell.colspan > 1 {
                    out.push_str(&format!(" colspan=\"{}\"", cell.colspan));
                }
                out.push('>');
                out.push_str(&escape_html(&cell.text));
                out.push_str("</");
                out.push_str(tag);
                out.push('>');
            }
            out.push_str("</tr>");
        }
        out.push_str("</table>");
        out
    }

    /// Normalized cell text used for comparisons/fusion.
    pub fn normalized_cell(&self, row: usize, column: usize) -> String {
        normalize_cell_text(self.cell_text(row, column))
    }

    /// Remove leading/trailing rows that have no text. Detail crops sometimes
    /// add an empty row that would otherwise make the grid shape incompatible.
    pub fn trim_empty_edges(&mut self) {
        while self
            .rows
            .first()
            .map(|row| row_text_empty(row))
            .unwrap_or(false)
        {
            self.rows.remove(0);
        }
        while self
            .rows
            .last()
            .map(|row| row_text_empty(row))
            .unwrap_or(false)
        {
            self.rows.pop();
        }
    }
}

fn row_text_empty(row: &[Option<TableCell>]) -> bool {
    row.iter().flatten().all(|cell| cell.text.trim().is_empty())
}

/// Normalize whitespace, non-breaking spaces, long dashes and quotes in a cell.
pub fn normalize_cell_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last_space = false;
    for ch in text.chars() {
        let mapped = match ch {
            '\u{a0}' | '\u{202f}' | '\t' | '\n' | '\r' => ' ',
            '–' | '—' | '−' => '-',
            '«' | '»' | '“' | '”' | '„' => '"',
            other => other,
        };
        if mapped == ' ' {
            if last_space {
                continue;
            }
            last_space = true;
        } else {
            last_space = false;
        }
        out.push(mapped);
    }
    out.trim().to_string()
}

/// Parse the first top-level table in `html` into a rectangular grid.
pub fn html_table_grid(html: &str) -> Option<TableGrid> {
    let raw_rows = collect_rows(html);
    if raw_rows.iter().all(Vec::is_empty) {
        return None;
    }

    #[derive(Clone)]
    enum Slot {
        Free,
        Covered,
        Origin(TableCell),
    }

    let mut grid: Vec<Vec<Slot>> = Vec::new();
    for (row_index, row) in raw_rows.iter().enumerate() {
        while grid.len() <= row_index {
            grid.push(Vec::new());
        }
        let mut column = 0usize;
        for raw in row {
            while column < grid[row_index].len() && !matches!(grid[row_index][column], Slot::Free) {
                column += 1;
            }
            for dr in 0..raw.rowspan as usize {
                let target_row = row_index + dr;
                while grid.len() <= target_row {
                    grid.push(Vec::new());
                }
                for dc in 0..raw.colspan as usize {
                    let target_column = column + dc;
                    if grid[target_row].len() <= target_column {
                        grid[target_row].resize_with(target_column + 1, || Slot::Free);
                    }
                    if matches!(grid[target_row][target_column], Slot::Free) {
                        grid[target_row][target_column] = if dr == 0 && dc == 0 {
                            Slot::Origin(TableCell {
                                text: raw.text.clone(),
                                rowspan: raw.rowspan as u32,
                                colspan: raw.colspan as u32,
                                header: raw.header,
                            })
                        } else {
                            Slot::Covered
                        };
                    }
                }
            }
            column += raw.colspan;
        }
    }

    let width = grid.iter().map(Vec::len).max().unwrap_or(0);
    if width == 0 {
        return None;
    }
    let rows = grid
        .into_iter()
        .map(|row| {
            let mut cells = Vec::with_capacity(width);
            for column in 0..width {
                cells.push(match row.get(column) {
                    Some(Slot::Origin(cell)) => Some(cell.clone()),
                    _ => None,
                });
            }
            cells
        })
        .collect::<Vec<_>>();

    let grid = TableGrid { rows };
    if grid.is_empty() {
        None
    } else {
        Some(grid)
    }
}

#[derive(Debug, Clone)]
struct RawCell {
    text: String,
    colspan: usize,
    rowspan: usize,
    header: bool,
}

/// Convert the first table in `html` to CSV, or `None` when there is no table
/// or it has no cells.
pub fn table_to_csv(html: &str) -> Option<String> {
    let grid = html_table_grid(html)?;
    let width = grid.width();
    if width == 0 {
        return None;
    }

    let mut csv = String::new();
    for row_index in 0..grid.rows.len() {
        let mut fields = Vec::with_capacity(width);
        for column in 0..width {
            fields.push(escape_csv_field(grid.cell_text(row_index, column)));
        }
        csv.push_str(&fields.join(","));
        csv.push('\n');
    }
    Some(csv)
}

fn collect_rows(html: &str) -> Vec<Vec<RawCell>> {
    let mut rows = Vec::new();
    let mut row: Option<Vec<RawCell>> = None;
    let mut cell: Option<(usize, usize, usize, bool)> = None; // content_start, colspan, rowspan, header
    let mut table_depth = 0usize;
    let mut started = false;
    let mut index = 0;

    while index < html.len() {
        let Some(relative) = html[index..].find('<') else {
            break;
        };
        let tag_start = index + relative;
        if html[tag_start..].starts_with("<!--") {
            index = html[tag_start + 4..]
                .find("-->")
                .map(|end| tag_start + 4 + end + 3)
                .unwrap_or(html.len());
            continue;
        }
        let Some(tag_end) = find_tag_end(html, tag_start) else {
            break;
        };
        let Some(tag) = TagInfo::parse(&html[tag_start..tag_end]) else {
            index = tag_end;
            continue;
        };

        match (tag.name.as_str(), tag.closing) {
            ("table", false) => {
                if table_depth == 0 {
                    started = true;
                }
                table_depth += 1;
            }
            ("table", true) => {
                table_depth = table_depth.saturating_sub(1);
                if started && table_depth == 0 {
                    break;
                }
            }
            ("tr", false) if table_depth == 1 => {
                if let Some(finished) = row.take() {
                    if !finished.is_empty() {
                        rows.push(finished);
                    }
                }
                row = Some(Vec::new());
            }
            ("tr", true) if table_depth == 1 => {
                if let Some(finished) = row.take() {
                    if !finished.is_empty() {
                        rows.push(finished);
                    }
                }
            }
            ("td" | "th", false) if table_depth == 1 => {
                if row.is_none() {
                    row = Some(Vec::new());
                }
                let colspan = attribute_usize(&tag, "colspan");
                let rowspan = attribute_usize(&tag, "rowspan");
                let header = tag.name == "th";
                if tag.self_closing {
                    if let Some(current) = row.as_mut() {
                        current.push(RawCell {
                            text: String::new(),
                            colspan,
                            rowspan,
                            header,
                        });
                    }
                } else {
                    cell = Some((tag_end, colspan, rowspan, header));
                }
            }
            ("td" | "th", true) if table_depth == 1 => {
                if let Some((content_start, colspan, rowspan, header)) = cell.take() {
                    let text = html_to_text(&html[content_start..tag_start]);
                    if let Some(current) = row.as_mut() {
                        current.push(RawCell {
                            text,
                            colspan,
                            rowspan,
                            header,
                        });
                    }
                }
            }
            _ => {}
        }

        index = tag_end;
    }

    if let Some(mut finished) = row {
        if let Some((content_start, colspan, rowspan, header)) = cell.take() {
            let text = html_to_text(&html[content_start..]);
            finished.push(RawCell {
                text,
                colspan,
                rowspan,
                header,
            });
        }
        if !finished.is_empty() {
            rows.push(finished);
        }
    }
    rows
}

fn attribute_usize(tag: &TagInfo, name: &str) -> usize {
    tag.attributes
        .iter()
        .find(|(attribute, _)| attribute == name)
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .unwrap_or(1)
        .clamp(1, 100)
}

fn escape_csv_field(field: &str) -> String {
    if field.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simple_table_becomes_csv_and_escapes_commas() {
        let html = r#"<table><tr><th>Товар</th><th>Сумма</th></tr>
            <tr><td>Болт, М8</td><td>100</td></tr></table>"#;
        assert_eq!(
            table_to_csv(html).unwrap(),
            "Товар,Сумма\n\"Болт, М8\",100\n"
        );
    }

    #[test]
    fn colspan_and_rowspan_fill_empty_cells() {
        let colspan = r#"<table><tr><td colspan="2">Итого</td></tr>
            <tr><td>A</td><td>B</td></tr></table>"#;
        assert_eq!(table_to_csv(colspan).unwrap(), "Итого,\nA,B\n");

        let rowspan = r#"<table><tr><td rowspan="2">A</td><td>B</td></tr>
            <tr><td>C</td></tr></table>"#;
        assert_eq!(table_to_csv(rowspan).unwrap(), "A,B\n,C\n");
    }

    #[test]
    fn grid_keeps_spans_on_origin_cells() {
        let html = r#"<table>
            <tr><th rowspan="2">Код</th><th colspan="2">Единица</th></tr>
            <tr><th>код</th><th>имя</th></tr>
            <tr><td>42</td><td>796</td><td>шт</td></tr>
        </table>"#;
        let grid = html_table_grid(html).unwrap();
        assert_eq!(grid.width(), 3);
        assert_eq!(grid.height(), 3);
        let origin = grid.rows[0][0].as_ref().unwrap();
        assert_eq!(origin.text, "Код");
        assert_eq!(origin.rowspan, 2);
        assert!(origin.header);
        assert!(grid.rows[1][0].is_none(), "rowspan covers this cell");
        assert_eq!(grid.rows[0][1].as_ref().unwrap().colspan, 2);
        assert_eq!(grid.cell_text(2, 2), "шт");
    }

    #[test]
    fn quoted_zero_parses_in_a_grid() {
        let html = r#"<table><tr><td>00-00000091</td><td>601 505.00</td></tr></table>"#;
        let grid = html_table_grid(html).unwrap();
        assert_eq!(grid.cell_text(0, 0), "00-00000091");
        assert_eq!(grid.cell_text(0, 1), "601 505.00");
        assert_eq!(grid.normalized_cell(0, 1), "601 505.00");
    }

    #[test]
    fn quotes_are_doubled_and_newlines_quoted() {
        let html = r#"<table><tr><td>Он сказал "да"</td><td>a<br>b</td></tr></table>"#;
        assert_eq!(
            table_to_csv(html).unwrap(),
            "\"Он сказал \"\"да\"\"\",a b\n"
        );
        assert_eq!(escape_csv_field("a\nb"), "\"a\nb\"");
    }

    #[test]
    fn nested_table_is_flattened_into_the_cell() {
        let html =
            r#"<table><tr><td>outer<table><tr><td>inner</td></tr></table></td></tr></table>"#;
        let csv = table_to_csv(html).unwrap();
        assert!(csv.contains("outer"), "{csv}");
        assert!(csv.contains("inner"), "{csv}");
    }

    #[test]
    fn no_table_returns_none() {
        assert!(table_to_csv("<p>no table</p>").is_none());
        assert!(table_to_csv("<table></table>").is_none());
        assert!(html_table_grid("<table></table>").is_none());
    }

    #[test]
    fn to_html_restores_spans() {
        let grid = html_table_grid(
            r#"<table><tr><th colspan="2">Итого</th></tr><tr><td>A</td><td>B</td></tr></table>"#,
        )
        .unwrap();
        let html = grid.to_html();
        assert!(html.contains("<th colspan=\"2\">Итого</th>"), "{html}");
        assert!(html.contains("<td>A</td><td>B</td>"), "{html}");
    }

    #[test]
    fn empty_edge_rows_are_trimmed() {
        let mut grid = html_table_grid(
            r#"<table><tr><td></td><td></td></tr><tr><td>A</td><td>B</td></tr><tr><td></td><td></td></tr></table>"#,
        )
        .unwrap();
        assert_eq!(grid.height(), 3);
        grid.trim_empty_edges();
        assert_eq!(grid.height(), 1);
        assert_eq!(grid.cell_text(0, 0), "A");
    }

    #[test]
    fn cell_text_normalization_unifies_spaces_and_dashes() {
        assert_eq!(
            normalize_cell_text("  «ЛЕС\u{a0}РЕСУРС» — да "),
            "\"ЛЕС РЕСУРС\" - да"
        );
    }
}
