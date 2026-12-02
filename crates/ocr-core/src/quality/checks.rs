//! Arithmetic and requisites checks.
//!
//! The checks never modify values. They produce explicit pass/fail records and
//! warnings; a failing sum is a signal for the user, not permission to rewrite
//! a number.

use std::collections::BTreeSet;

use super::fields::{ExtractedFields, FieldKind};
use super::money::{
    parse_money_kopecks, parse_price_ten_thousandths, parse_quantity_milli,
    parse_quantity_ten_thousandths, parse_rate_hundredths, quantity_variants,
};
use super::report::{CheckStatus, QualityCheck};
use crate::table::TableGrid;

/// Tolerance for a single row check, in kopecks.
const ROW_TOLERANCE: i128 = 2;
/// Tolerance for a total check, in kopecks.
const TOTAL_TOLERANCE: i128 = 1;

/// Run INN/KPP and every recognized table check.
pub fn run_checks(
    fields: &ExtractedFields,
    tables: &[TableGrid],
) -> (Vec<QualityCheck>, Vec<String>) {
    let mut checks = Vec::new();
    let mut warnings = Vec::new();

    for (kind, id) in [
        (FieldKind::SellerInn, "inn_seller"),
        (FieldKind::BuyerInn, "inn_buyer"),
    ] {
        if let Some(hit) = fields.get(&kind) {
            let valid = hit
                .valid
                .unwrap_or_else(|| super::inn::inn_valid(&hit.value));
            checks.push(QualityCheck {
                id: id.to_string(),
                status: if valid {
                    CheckStatus::Pass
                } else {
                    CheckStatus::Fail
                },
                detail: if valid {
                    "checksum ok".to_string()
                } else {
                    format!(
                        "invalid INN checksum ({} digits)",
                        hit.value.chars().filter(|c| c.is_ascii_digit()).count()
                    )
                },
            });
            if !valid {
                warnings.push(format!("{id}: INN {} failed the FNS checksum", hit.value));
            }
        }
    }

    for (kind, id) in [
        (FieldKind::SellerKpp, "kpp_seller"),
        (FieldKind::BuyerKpp, "kpp_buyer"),
    ] {
        if let Some(hit) = fields.get(&kind) {
            let valid = hit
                .valid
                .unwrap_or_else(|| super::inn::kpp_valid(&hit.value));
            checks.push(QualityCheck {
                id: id.to_string(),
                status: if valid {
                    CheckStatus::Pass
                } else {
                    CheckStatus::Fail
                },
                detail: if valid {
                    "format ok".to_string()
                } else {
                    "KPP must be exactly 9 digits".to_string()
                },
            });
            if !valid {
                warnings.push(format!("{id}: KPP {} is not 9 digits", hit.value));
            }
        }
    }

    for (index, grid) in tables.iter().enumerate() {
        let (table_checks, table_warnings) = analyze_table(grid, index);
        checks.extend(table_checks);
        warnings.extend(table_warnings);
    }

    (checks, warnings)
}

/// Analyze one table grid: row arithmetic and totals.
pub fn analyze_table(grid: &TableGrid, table_index: usize) -> (Vec<QualityCheck>, Vec<String>) {
    let Some(columns) = detect_table_columns(grid) else {
        return (Vec::new(), Vec::new());
    };
    let mut checks = Vec::new();
    let mut warnings = Vec::new();
    let prefix = if table_index == 0 {
        "table".to_string()
    } else {
        format!("table_{}", table_index + 1)
    };

    let mut sums = ColumnSums::default();
    let mut data_row = 0usize;
    for row_index in columns.header_rows..grid.height() {
        let first_text = first_non_empty(grid, row_index);
        let lower = first_text.to_lowercase();
        let is_total = lower.contains("всего") || lower.contains("итого");
        if is_total {
            continue;
        }
        let row_has_data = columns
            .quantity
            .into_iter()
            .chain(columns.price)
            .chain(columns.total)
            .chain(columns.vat_amount)
            .chain(columns.total_with_vat)
            .any(|column| !is_blank(grid.cell_text(row_index, column)));
        if !row_has_data {
            continue;
        }
        data_row += 1;
        let quantity_text = columns
            .quantity
            .map(|column| grid.cell_text(row_index, column))
            .unwrap_or_default();
        let price_text = columns
            .price
            .map(|column| grid.cell_text(row_index, column))
            .unwrap_or_default();
        let total_text = columns
            .total
            .map(|column| grid.cell_text(row_index, column))
            .unwrap_or_default();
        let vat_text = columns
            .vat_amount
            .map(|column| grid.cell_text(row_index, column))
            .unwrap_or_default();
        let with_vat_text = columns
            .total_with_vat
            .map(|column| grid.cell_text(row_index, column))
            .unwrap_or_default();
        let rate_text = columns
            .vat_rate
            .map(|column| grid.cell_text(row_index, column))
            .unwrap_or_default();

        let price = parse_money_kopecks(price_text);
        let total = parse_money_kopecks(total_text);
        let vat = parse_money_kopecks(vat_text);
        let with_vat = parse_money_kopecks(with_vat_text);
        let rate = parse_rate_hundredths(rate_text);
        let quantity = quantity_variants(quantity_text);

        if let Some(value) = price {
            sums.price = Some(sums.price.unwrap_or(0) + value as i128);
        }
        if let Some(value) = total {
            sums.total = Some(sums.total.unwrap_or(0) + value as i128);
        }
        if let Some(value) = vat {
            sums.vat = Some(sums.vat.unwrap_or(0) + value as i128);
        }
        if let Some(value) = with_vat {
            sums.with_vat = Some(sums.with_vat.unwrap_or(0) + value as i128);
        }

        let mut details = Vec::new();
        let mut row_ok = true;
        if let (Some(price), Some(total), true) = (price, total, !quantity.is_empty()) {
            let chosen = choose_quantity(&quantity, price as i128, total as i128);
            let exact_quantity = parse_quantity_ten_thousandths(&quantity_text);
            let exact_price = parse_price_ten_thousandths(&price_text);
            let (expected, tolerance) = match (exact_quantity, exact_price) {
                (Some(quantity_10k), Some(price_10k)) => {
                    let product = quantity_10k as i128 * price_10k as i128;
                    let expected = (product + 500_000) / 1_000_000;
                    let tolerance = if super::money::has_more_than_two_decimals(&price_text) {
                        ROW_TOLERANCE as u128
                    } else {
                        // The printed price may hide sub-kopeck digits; allow
                        // up to half a kopeck per unit plus the normal slack.
                        ((quantity_10k.unsigned_abs() as u128 + 9_999) / 10_000 / 2).max(1)
                            + ROW_TOLERANCE as u128
                    };
                    (expected, tolerance)
                }
                _ => {
                    let expected = (chosen as i128 * price as i128) / 1000;
                    (expected, ROW_TOLERANCE as u128)
                }
            };
            if (expected - total as i128).unsigned_abs() <= tolerance {
                details.push(format!(
                    "{quantity} × {price} = {total}",
                    quantity = display_quantity(&quantity_text, chosen),
                    price = super::money::format_money(price),
                    total = super::money::format_money(total)
                ));
            } else {
                row_ok = false;
                details.push(format!(
                    "{quantity} × {price} != {total} (expected {expected})",
                    quantity = display_quantity(&quantity_text, chosen),
                    price = super::money::format_money(price),
                    total = super::money::format_money(total),
                    expected = super::money::format_money(expected as i64)
                ));
            }
        }
        if let (Some(total), Some(rate), Some(vat)) = (total, rate, vat) {
            let expected = (total as i128 * rate as i128) / 10_000;
            if (expected - vat as i128).unsigned_abs() <= ROW_TOLERANCE as u128 {
                details.push(format!(
                    "{rate}% = {vat}",
                    rate = display_rate(&rate_text, rate),
                    vat = super::money::format_money(vat)
                ));
            } else {
                row_ok = false;
                details.push(format!(
                    "{rate}% != {vat} (expected {expected})",
                    rate = display_rate(&rate_text, rate),
                    vat = super::money::format_money(vat),
                    expected = super::money::format_money(expected as i64)
                ));
            }
        }
        if let (Some(total), Some(vat), Some(with_vat)) = (total, vat, with_vat) {
            let expected = total as i128 + vat as i128;
            if (expected - with_vat as i128).unsigned_abs() <= ROW_TOLERANCE as u128 {
                details.push(format!(
                    "итого {with_vat}",
                    with_vat = super::money::format_money(with_vat)
                ));
            } else {
                row_ok = false;
                details.push(format!(
                    "итого {with_vat} != {expected}",
                    with_vat = super::money::format_money(with_vat),
                    expected = super::money::format_money(expected as i64)
                ));
            }
        }

        if details.is_empty() {
            warn_unparsed(
                &mut warnings,
                row_index,
                [
                    ("quantity", quantity_text),
                    ("price", price_text),
                    ("total", total_text),
                    ("vat", vat_text),
                    ("total_with_vat", with_vat_text),
                ],
            );
            continue;
        }
        let id = format!("{prefix}_row_{data_row}");
        if !row_ok {
            warnings.push(format!(
                "{id}: arithmetic mismatch ({} )",
                details.join("; ")
            ));
        }
        checks.push(QualityCheck {
            id,
            status: if row_ok {
                CheckStatus::Pass
            } else {
                CheckStatus::Fail
            },
            detail: details.join("; "),
        });
    }

    if let Some(total_check) = totals_check(grid, &columns, &sums, &prefix) {
        if total_check.status == CheckStatus::Fail {
            warnings.push(format!("{}: totals mismatch", total_check.id));
        }
        checks.push(total_check);
    }

    (checks, warnings)
}

fn totals_check(
    grid: &TableGrid,
    columns: &TableColumns,
    sums: &ColumnSums,
    prefix: &str,
) -> Option<QualityCheck> {
    let total_row = (columns.header_rows..grid.height()).find(|row| {
        let text = first_non_empty(grid, *row).to_lowercase();
        text.contains("всего") || text.contains("итого")
    })?;
    let numeric: Vec<(usize, i64)> = (0..grid.width())
        .filter_map(|column| {
            parse_money_kopecks(grid.cell_text(total_row, column)).map(|value| (column, value))
        })
        .collect();
    let mut details = Vec::new();
    let mut ok = true;
    let mut checked = false;
    let mut used = BTreeSet::new();
    for (label, column, expected) in [
        ("total", columns.total, sums.total),
        ("vat", columns.vat_amount, sums.vat),
        ("total_with_vat", columns.total_with_vat, sums.with_vat),
    ] {
        let (Some(column), Some(sum)) = (column, expected) else {
            continue;
        };
        checked = true;
        let direct = numeric
            .iter()
            .find(|(candidate, _)| *candidate == column && !used.contains(candidate))
            .copied();
        if let Some((candidate, value)) = direct {
            if (value as i128 - sum).unsigned_abs() <= TOTAL_TOLERANCE as u128 {
                used.insert(candidate);
                details.push(format!(
                    "{label} {value} = sum",
                    value = super::money::format_money(value)
                ));
                continue;
            }
        }
        // A totals row sometimes drops one column (for example the VAT rate),
        // shifting the amounts left. Match by value before declaring a failure.
        let shifted = numeric
            .iter()
            .find(|(candidate, value)| {
                !used.contains(candidate)
                    && (*value as i128 - sum).unsigned_abs() <= TOTAL_TOLERANCE as u128
            })
            .copied();
        if let Some((candidate, value)) = shifted {
            used.insert(candidate);
            details.push(format!(
                "{label} {value} = sum (column shift)",
                value = super::money::format_money(value)
            ));
        } else if let Some((candidate, value)) = direct {
            used.insert(candidate);
            ok = false;
            details.push(format!(
                "{label} {value} != sum {sum}",
                value = super::money::format_money(value),
                sum = super::money::format_money(sum as i64)
            ));
        } else {
            ok = false;
            details.push(format!(
                "{label}: no cell matches sum {sum}",
                sum = super::money::format_money(sum as i64)
            ));
        }
    }
    if !checked {
        return None;
    }
    Some(QualityCheck {
        id: format!("{prefix}_total"),
        status: if ok {
            CheckStatus::Pass
        } else {
            CheckStatus::Fail
        },
        detail: details.join("; "),
    })
}

fn choose_quantity(variants: &[i64], price: i128, total: i128) -> i64 {
    for variant in variants {
        let expected = (*variant as i128 * price) / 1000;
        if (expected - total).unsigned_abs() <= ROW_TOLERANCE as u128 {
            return *variant;
        }
    }
    variants.first().copied().unwrap_or(0)
}

fn display_quantity(text: &str, milli: i64) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        super::money::format_quantity(milli)
    } else {
        trimmed.to_string()
    }
}

fn display_rate(text: &str, hundredths: i64) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        format!("{}", hundredths as f64 / 100.0)
    } else {
        trimmed.trim_end_matches('%').trim().to_string()
    }
}

fn warn_unparsed(warnings: &mut Vec<String>, row_index: usize, values: [(&str, &str); 5]) {
    for (label, value) in values {
        let trimmed = value.trim();
        if trimmed.is_empty() || is_placeholder(trimmed) {
            continue;
        }
        if parse_money_kopecks(trimmed).is_none() && parse_quantity_milli(trimmed).is_none() {
            warnings.push(format!(
                "table row {}: cannot parse {label} \"{}\"",
                row_index + 1,
                trimmed
            ));
        }
    }
}

fn is_blank(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed.is_empty() || is_placeholder(trimmed)
}

fn is_placeholder(value: &str) -> bool {
    matches!(
        value.to_lowercase().as_str(),
        "—" | "-" | "–" | "x" | "х" | "--" | "без акциза"
    )
}

fn first_non_empty(grid: &TableGrid, row: usize) -> String {
    grid.rows
        .get(row)
        .map(|cells| {
            cells
                .iter()
                .flatten()
                .map(|cell| cell.text.trim())
                .find(|text| !text.is_empty())
                .unwrap_or("")
                .to_string()
        })
        .unwrap_or_default()
}

/// Column positions recognized in an invoice table.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TableColumns {
    pub header_rows: usize,
    pub code: Option<usize>,
    pub name: Option<usize>,
    pub quantity: Option<usize>,
    pub price: Option<usize>,
    pub total: Option<usize>,
    pub vat_amount: Option<usize>,
    pub total_with_vat: Option<usize>,
    pub vat_rate: Option<usize>,
}

/// Find the known invoice columns in a table; `None` when the table is not a
/// recognizable invoice/act table.
pub fn detect_table_columns(grid: &TableGrid) -> Option<TableColumns> {
    TableColumns::detect(grid)
}

impl TableColumns {
    fn detect(grid: &TableGrid) -> Option<Self> {
        let header_rows = (0..grid.height())
            .take_while(|row| {
                grid.rows
                    .get(*row)
                    .map(|cells| cells.iter().flatten().any(|cell| cell.header))
                    .unwrap_or(false)
            })
            .count();
        let header_rows = if header_rows > 0 { header_rows } else { 1 };
        if grid.height() <= header_rows {
            return None;
        }
        let width = grid.width();
        let mut headers = vec![String::new(); width];
        for row in 0..header_rows.min(grid.height()) {
            for (column, cell) in grid.rows[row].iter().enumerate() {
                let Some(cell) = cell else {
                    continue;
                };
                let span = (cell.colspan as usize).max(1);
                for offset in 0..span {
                    let target = column + offset;
                    if target >= width {
                        break;
                    }
                    if !headers[target].is_empty() {
                        headers[target].push(' ');
                    }
                    headers[target].push_str(cell.text.trim());
                }
            }
        }
        let normalized: Vec<String> = headers
            .iter()
            .map(|text| text.to_lowercase().replace('\u{a0}', " "))
            .collect();

        let find =
            |predicate: &dyn Fn(&str) -> bool| normalized.iter().position(|text| predicate(text));
        let code = find(&|text| text.contains("код товара"));
        let name = find(&|text| text.contains("наименование"));
        let quantity = find(&|text| text.contains("количество"));
        let price = find(&|text| text.contains("цена") && !text.contains("стоимость"));
        let total = find(&|text| {
            (text.contains("стоимость") && text.contains("без налога"))
                || (text.contains("стоимость товаров") && !text.contains("с налогом"))
        });
        let vat_amount = find(&|text| text.contains("сумма налога"));
        let total_with_vat = find(&|text| text.contains("с налогом"));
        let vat_rate = find(&|text| text.contains("налоговая ставка"));

        if quantity.is_none()
            && price.is_none()
            && total.is_none()
            && vat_amount.is_none()
            && total_with_vat.is_none()
        {
            return None;
        }
        Some(Self {
            header_rows,
            code,
            name,
            quantity,
            price,
            total,
            vat_amount,
            total_with_vat,
            vat_rate,
        })
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct ColumnSums {
    price: Option<i128>,
    total: Option<i128>,
    vat: Option<i128>,
    with_vat: Option<i128>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quality::fields::extract_fields;
    use crate::table::html_table_grid;
    use crate::LayoutBlock;

    fn block_at(bbox: [u32; 4], text: &str) -> LayoutBlock {
        LayoutBlock {
            bbox,
            label: "Text".to_string(),
            content: format!("<p>{text}</p>"),
            text: text.to_string(),
        }
    }

    fn invoice_table() -> TableGrid {
        html_table_grid(
            r#"<table>
              <thead>
                <tr><th>Код товара</th><th>Наименование</th><th>Количество</th><th>Цена</th><th>Стоимость товаров без налога - всего</th><th>Налоговая ставка</th><th>Сумма налога</th><th>Стоимость с налогом - всего</th></tr>
              </thead>
              <tbody>
                <tr><td>00-00000091</td><td>Услуга</td><td>1,000</td><td>601 505.00</td><td>601 505.00</td><td>5%</td><td>30 075.25</td><td>631 580.25</td></tr>
                <tr><td colspan="4"><b>Всего к оплате</b></td><td>601 505.00</td><td></td><td>30 075.25</td><td>631 580.25</td></tr>
              </tbody>
            </table>"#,
        )
        .unwrap()
    }

    #[test]
    fn target_like_table_passes_every_row_and_total() {
        let grid = invoice_table();
        let (checks, warnings) = analyze_table(&grid, 0);
        assert!(warnings.is_empty(), "{warnings:?}");
        let row = checks
            .iter()
            .find(|check| check.id == "table_row_1")
            .unwrap();
        assert_eq!(row.status, CheckStatus::Pass);
        assert!(row.detail.contains("601"), "{}", row.detail);
        let total = checks
            .iter()
            .find(|check| check.id == "table_total")
            .unwrap();
        assert_eq!(total.status, CheckStatus::Pass, "{}", total.detail);
    }

    #[test]
    fn a_wrong_total_is_reported_not_fixed() {
        let grid = html_table_grid(
            r#"<table><tr><th>Количество</th><th>Цена</th><th>Стоимость без налога</th></tr>
               <tr><td>1,000</td><td>100.00</td><td>101.00</td></tr></table>"#,
        )
        .unwrap();
        let (checks, warnings) = analyze_table(&grid, 0);
        assert_eq!(checks[0].status, CheckStatus::Fail);
        assert!(warnings
            .iter()
            .any(|warning| warning.contains("arithmetic")));
        assert_eq!(grid.cell_text(1, 2), "101.00", "the grid is untouched");
    }

    #[test]
    fn four_decimal_unit_prices_are_checked_exactly() {
        let grid = html_table_grid(
            r#"<table><tr><th>Количество</th><th>Цена</th><th>Стоимость без налога</th></tr>
               <tr><td>14.0000</td><td>1 885.2457</td><td>26 393.44</td></tr></table>"#,
        )
        .unwrap();
        let (checks, warnings) = analyze_table(&grid, 0);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(checks[0].status, CheckStatus::Pass, "{:?}", checks[0]);
    }

    #[test]
    fn hidden_subkopeck_price_rounding_is_tolerated() {
        let grid = html_table_grid(
            r#"<table><tr><th>Количество</th><th>Цена</th><th>Стоимость без налога</th></tr>
               <tr><td>42</td><td>631,15</td><td>26 508,20</td></tr></table>"#,
        )
        .unwrap();
        let (checks, warnings) = analyze_table(&grid, 0);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(checks[0].status, CheckStatus::Pass, "{:?}", checks[0]);
    }

    #[test]
    fn totals_row_with_a_missing_rate_column_is_aligned_by_value() {
        let grid = html_table_grid(
            r#"<table>
              <tr><th>Наименование</th><th>Количество</th><th>Цена</th><th>Стоимость без налога</th><th>Налоговая ставка</th><th>Сумма налога</th><th>Стоимость с налогом</th></tr>
              <tr><td>Товар</td><td>1</td><td>514,29</td><td>514,29</td><td>5%</td><td>25,71</td><td>540,00</td></tr>
              <tr><td>Товар 2</td><td>1</td><td>547,62</td><td>547,62</td><td>5%</td><td>27,38</td><td>575,00</td></tr>
              <tr><td colspan="3">Всего к оплате</td><td>1 061,91</td><td>53,09</td><td>1 115,00</td><td></td></tr>
            </table>"#,
        )
        .unwrap();
        let (checks, warnings) = analyze_table(&grid, 0);
        let total = checks
            .iter()
            .find(|check| check.id == "table_total")
            .unwrap();
        assert_eq!(total.status, CheckStatus::Pass, "{}", total.detail);
        assert!(total.detail.contains("column shift"), "{}", total.detail);
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn totals_check_catches_a_bad_sum() {
        let grid = html_table_grid(
            r#"<table><tr><th>Количество</th><th>Цена</th><th>Стоимость без налога</th></tr>
               <tr><td>1,000</td><td>100.00</td><td>100.00</td></tr>
               <tr><td>1,000</td><td>50.00</td><td>50.00</td></tr>
               <tr><td colspan="2">Всего</td><td>999.00</td></tr></table>"#,
        )
        .unwrap();
        let (checks, warnings) = analyze_table(&grid, 0);
        let total = checks
            .iter()
            .find(|check| check.id == "table_total")
            .unwrap();
        assert_eq!(total.status, CheckStatus::Fail);
        assert!(warnings.iter().any(|warning| warning.contains("totals")));
    }

    #[test]
    fn inn_and_kpp_checks_use_the_extracted_fields() {
        let blocks = vec![
            block_at([50, 100, 200, 120], "Продавец: ООО \"Ромашка\""),
            block_at(
                [300, 100, 700, 120],
                "ИНН/КПП продавца 7701304585/771701001",
            ),
            block_at([1000, 100, 1200, 120], "Покупатель: ООО \"Лютик\""),
            block_at(
                [1300, 100, 1700, 120],
                "ИНН/КПП покупателя 3808156861/381101001",
            ),
        ];
        let fields = extract_fields(&blocks);
        let (checks, warnings) = run_checks(&fields, &[]);
        assert!(warnings.is_empty(), "{warnings:?}");
        for id in ["inn_seller", "inn_buyer", "kpp_seller", "kpp_buyer"] {
            let check = checks.iter().find(|check| check.id == id).unwrap();
            assert_eq!(check.status, CheckStatus::Pass, "{id}");
        }
    }

    #[test]
    fn invalid_inn_fails_and_warns() {
        // Extraction rejects a bad checksum; the check itself still reports a
        // manually supplied invalid value (for example from a cached report).
        let mut fields = crate::quality::fields::ExtractedFields::new();
        fields.insert(
            crate::quality::fields::FieldKind::SellerInn,
            crate::quality::fields::FieldHit {
                value: "7701304586".to_string(),
                normalized: "7701304586".to_string(),
                block_index: 0,
                valid: Some(false),
            },
        );
        let (checks, warnings) = run_checks(&fields, &[]);
        assert_eq!(checks[0].status, CheckStatus::Fail);
        assert!(warnings[0].contains("checksum"));
    }
}
