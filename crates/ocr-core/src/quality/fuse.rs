//! Candidate normalization and fusion for the detail pass.
//!
//! The first pass and every detail scale produce a candidate. Values are
//! normalized before voting (money to kopecks, quantities to thousandths,
//! dates to `DD.MM.YYYY`, INN/KPP validated). A bounded arithmetic solver can
//! resolve numeric disagreements, but it never fabricates a solution: when no
//! combination satisfies the row, the best-supported original candidate is
//! kept and a warning is recorded.

use std::collections::BTreeMap;

use crate::table::{normalize_cell_text, TableCell, TableGrid};

use super::checks::{analyze_table, detect_table_columns, TableColumns};
use super::fields::{ExtractedFields, FieldHit, FieldKind};
use super::money::{
    parse_money_kopecks, parse_quantity_milli, parse_rate_hundredths, quantity_variants,
};
use super::report::{Confidence, FieldCandidate};

/// One table candidate from a scale.
#[derive(Debug, Clone)]
pub struct TableCandidate {
    pub grid: TableGrid,
    pub scale: u32,
    pub source: String,
}

/// Fused table plus the evidence.
#[derive(Debug, Clone)]
pub struct FusedTable {
    pub grid: TableGrid,
    pub confidence: Confidence,
    pub votes: u32,
    pub cells_changed: usize,
    pub arithmetic_pass: bool,
    pub critical_disagreements: usize,
    pub warnings: Vec<String>,
    pub notes: Vec<String>,
}

/// One field candidate from a scale.
#[derive(Debug, Clone)]
pub struct FieldCandidateEntry {
    pub kind: FieldKind,
    pub hit: FieldHit,
    pub scale: u32,
    pub source: String,
}

/// A fused field value ready for the report and optional content editing.
#[derive(Debug, Clone)]
pub struct FusedField {
    pub kind: FieldKind,
    pub value: String,
    pub original: String,
    pub confidence: Confidence,
    pub votes: u32,
    pub valid: Option<bool>,
    pub page: u32,
    pub block_index: usize,
    pub candidates: Vec<FieldCandidate>,
}

impl FusedField {
    pub fn changed(&self) -> bool {
        self.value != self.original
    }
}

/// Fuse table candidates. The base candidate is authoritative when scales
/// disagree without a valid arithmetic solution.
pub fn fuse_tables(candidates: &[TableCandidate]) -> Option<FusedTable> {
    if candidates.is_empty() {
        return None;
    }
    let reference_index = candidates
        .iter()
        .position(|candidate| candidate.source == "base")
        .unwrap_or(0);
    let trimmed: Vec<TableGrid> = candidates
        .iter()
        .map(|candidate| {
            let mut grid = candidate.grid.clone();
            grid.trim_empty_edges();
            grid
        })
        .collect();
    let reference = &trimmed[reference_index];
    let rows = reference.height();
    let columns = reference.width();
    if rows == 0 || columns == 0 {
        return None;
    }

    let mut warnings = Vec::new();
    let table_columns = detect_table_columns(reference);
    let header_rows = table_columns
        .as_ref()
        .map(|columns| columns.header_rows)
        .unwrap_or(0);
    let mut normalized: Vec<TableGrid> = Vec::new();
    for (index, candidate) in candidates.iter().enumerate() {
        let grid = &trimmed[index];
        if grid.height() == rows && grid.width() == columns {
            normalized.push(grid.clone());
        } else if let Some(aligned) = align_to_reference(grid, reference, header_rows) {
            warnings.push(format!(
                "scale {}: table aligned from {}x{} to {}x{}",
                candidate.scale,
                grid.width(),
                grid.height(),
                columns,
                rows
            ));
            normalized.push(aligned);
        } else {
            warnings.push(format!(
                "scale {}: table shape {}x{} differs from {}x{}; ignored",
                candidate.scale,
                grid.width(),
                grid.height(),
                columns,
                rows
            ));
        }
    }
    let compatible: Vec<&TableGrid> = normalized.iter().collect();
    let mut fused = reference.clone();
    let mut confidence = vec![vec![Confidence::High; columns]; rows];
    let mut cells_changed = 0usize;
    let mut notes = Vec::new();

    if compatible.len() < 2 {
        notes.push("only one comparable table candidate; base already matches fused".to_string());
        return Some(FusedTable {
            grid: fused.clone(),
            confidence: Confidence::Medium,
            votes: 1,
            cells_changed: 0,
            arithmetic_pass: table_arithmetic_pass(&fused),
            critical_disagreements: 0,
            warnings,
            notes,
        });
    }

    for row in 0..rows {
        for column in 0..columns {
            // Header rows are structural; a crop may omit or re-span them.
            // Keep the first-pass header and fuse the data/totals rows.
            if row < header_rows {
                continue;
            }
            let Some(reference_cell) = reference.rows[row][column].as_ref() else {
                continue;
            };
            let kind = cell_kind(table_columns.as_ref(), column);
            let values: Vec<String> = compatible
                .iter()
                .filter_map(|grid| grid.rows[row][column].as_ref())
                .map(|cell| cell.text.clone())
                .collect();
            if values.is_empty() {
                continue;
            }
            let keys: Vec<String> = values.iter().map(|value| cell_key(kind, value)).collect();
            let base_key = cell_key(kind, &reference_cell.text);
            let (chosen_key, cell_confidence) = vote_cell(kind, &keys, &base_key);
            confidence[row][column] = cell_confidence;
            if chosen_key != base_key {
                if let Some(index) = keys.iter().position(|key| *key == chosen_key) {
                    let cell = TableCell {
                        text: values[index].clone(),
                        rowspan: reference_cell.rowspan,
                        colspan: reference_cell.colspan,
                        header: reference_cell.header,
                    };
                    fused.rows[row][column] = Some(cell);
                    cells_changed += 1;
                }
            }
        }
    }

    if let Some(columns) = table_columns {
        let solver = solve_rows(
            &compatible,
            &reference.clone(),
            &mut fused,
            &columns,
            &mut confidence,
        );
        cells_changed += solver.cells_changed;
        warnings.extend(solver.warnings);
    }

    let arithmetic_pass = table_arithmetic_pass(&fused);
    let (critical_total, critical_low, low_cells) =
        count_critical_disagreements(reference, &confidence, table_columns.as_ref());
    let base_matches = fused == *reference;
    let ratio = if critical_total == 0 {
        0.0
    } else {
        critical_low as f64 / critical_total as f64
    };
    let confidence = if !arithmetic_pass {
        Confidence::Low
    } else if base_matches {
        if critical_low == 0 {
            Confidence::High
        } else {
            Confidence::Medium
        }
    } else if critical_low == 0 {
        Confidence::High
    } else if ratio <= 0.05 {
        Confidence::Medium
    } else {
        Confidence::Low
    };

    if cells_changed == 0 {
        notes.push("base already matches fused".to_string());
    }
    if critical_low > 0 {
        let shown = low_cells
            .iter()
            .take(8)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        if confidence == Confidence::Low {
            warnings.push(format!(
                "table: {critical_low} critical cell(s) disagree ({shown}); original kept"
            ));
        } else {
            notes.push(format!(
                "candidate differences in {critical_low} critical cell(s) ({shown}); base kept"
            ));
        }
    }
    if confidence == Confidence::Low && !arithmetic_pass {
        warnings.push("table arithmetic failed after fusion; original kept".to_string());
    }
    let votes = compatible.len() as u32;
    Some(FusedTable {
        grid: fused,
        confidence,
        votes,
        cells_changed,
        arithmetic_pass,
        critical_disagreements: critical_low,
        warnings,
        notes,
    })
}

fn table_arithmetic_pass(grid: &TableGrid) -> bool {
    let (checks, _) = analyze_table(grid, 0);
    !checks
        .iter()
        .any(|check| check.status == super::report::CheckStatus::Fail)
}

fn count_critical_disagreements(
    reference: &TableGrid,
    confidence: &[Vec<Confidence>],
    columns: Option<&TableColumns>,
) -> (usize, usize, Vec<String>) {
    let header_rows = columns.map(|columns| columns.header_rows).unwrap_or(0);
    let mut total = 0usize;
    let mut low = 0usize;
    let mut low_cells = Vec::new();
    for row in header_rows..reference.height() {
        let total_row = first_text(reference, row).to_lowercase();
        let total_row = total_row.contains("всего") || total_row.contains("итого");
        for column in 0..reference.width() {
            if reference.rows[row][column].is_none() {
                continue;
            }
            let critical = is_critical(columns, column, total_row);
            if critical {
                total += 1;
            }
            if confidence[row][column] == Confidence::Low {
                low_cells.push(format!("r{}c{}", row + 1, column + 1));
                if critical {
                    low += 1;
                }
            }
        }
    }
    (total, low, low_cells)
}

fn is_critical(columns: Option<&TableColumns>, column: usize, total_row: bool) -> bool {
    let Some(columns) = columns else {
        return false;
    };
    if total_row {
        return is_numeric_column(columns, column);
    }
    columns.code == Some(column)
        || columns.name == Some(column)
        || is_numeric_column(columns, column)
}

fn is_numeric_column(columns: &TableColumns, column: usize) -> bool {
    columns.quantity == Some(column)
        || columns.price == Some(column)
        || columns.total == Some(column)
        || columns.vat_amount == Some(column)
        || columns.total_with_vat == Some(column)
        || columns.vat_rate == Some(column)
}

fn vote_cell(kind: CellKind, keys: &[String], base_key: &str) -> (String, Confidence) {
    if keys.is_empty() {
        return (base_key.to_string(), Confidence::Low);
    }
    if keys.iter().all(|key| key == &keys[0]) {
        return (keys[0].clone(), Confidence::High);
    }
    if kind == CellKind::Name {
        let all_close = keys
            .iter()
            .all(|left| keys.iter().all(|right| similarity(left, right) >= 0.95));
        if all_close {
            return (base_key.to_string(), Confidence::High);
        }
    }
    if kind.is_numeric() {
        let mut counts: BTreeMap<&str, u32> = BTreeMap::new();
        for key in keys {
            *counts.entry(key.as_str()).or_default() += 1;
        }
        if let Some((majority, votes)) = counts
            .iter()
            .max_by_key(|(_, votes)| **votes)
            .map(|(key, votes)| (*key, *votes))
        {
            if votes >= 2 {
                return (majority.to_string(), Confidence::Medium);
            }
        }
    }
    vote_key(keys, base_key)
}

/// Fuse header fields. INN/KPP are filtered by checksum first; other fields use
/// exact normalized voting and only change the base when it agrees with the
/// majority (or a majority of valid tax ids overrides it).
pub fn fuse_fields(
    entries: &[FieldCandidateEntry],
) -> (BTreeMap<FieldKind, FusedField>, Vec<String>) {
    let mut grouped: BTreeMap<FieldKind, Vec<&FieldCandidateEntry>> = BTreeMap::new();
    for entry in entries {
        grouped.entry(entry.kind).or_default().push(entry);
    }
    let mut fused = BTreeMap::new();
    let mut warnings = Vec::new();

    for (kind, group) in grouped {
        let base = group
            .iter()
            .find(|entry| entry.source == "base")
            .copied()
            .unwrap_or(group[0]);
        let candidates: Vec<FieldCandidate> = group
            .iter()
            .map(|entry| FieldCandidate {
                value: entry.hit.value.clone(),
                scale: entry.scale,
                valid: entry.hit.valid,
                source: entry.source.clone(),
            })
            .collect();

        let (chosen, confidence) = if kind.is_tax_id() {
            fuse_tax_id(kind, &group, base, &mut warnings)
        } else {
            fuse_text_field(kind, &group, base, &mut warnings)
        };
        let votes = chosen.votes;
        fused.insert(
            kind,
            FusedField {
                kind,
                value: chosen.value,
                original: base.hit.value.clone(),
                confidence,
                votes,
                valid: chosen.valid,
                page: 1,
                block_index: chosen.block_index,
                candidates,
            },
        );
    }

    drop_inconsistent_tax_ids(&mut fused, entries, &mut warnings);
    (fused, warnings)
}

/// A 12-digit INN belongs to an individual entrepreneur and has no KPP. The
/// detail crop also sees the other party's tax ids when the header is wide;
/// drop a detail-only KPP that merely repeats the other side.
fn drop_inconsistent_tax_ids(
    fused: &mut BTreeMap<FieldKind, FusedField>,
    entries: &[FieldCandidateEntry],
    warnings: &mut Vec<String>,
) {
    let seller_inn_digits = fused
        .get(&FieldKind::SellerInn)
        .map(|field| field.value.chars().filter(|ch| ch.is_ascii_digit()).count());
    if seller_inn_digits == Some(12) {
        if let Some(removed) = fused.remove(&FieldKind::SellerKpp) {
            warnings.push(format!(
                "seller_kpp {} ignored: a 12-digit INN has no KPP",
                removed.value
            ));
        }
    }
    let has_base = |kind: FieldKind| {
        entries
            .iter()
            .any(|entry| entry.kind == kind && entry.source == "base")
    };
    let seller_kpp = fused
        .get(&FieldKind::SellerKpp)
        .map(|field| field.value.clone());
    let buyer_kpp = fused
        .get(&FieldKind::BuyerKpp)
        .map(|field| field.value.clone());
    if let (Some(seller), Some(buyer)) = (seller_kpp, buyer_kpp) {
        if seller == buyer && !has_base(FieldKind::SellerKpp) {
            fused.remove(&FieldKind::SellerKpp);
            warnings.push(format!("seller_kpp {seller} ignored: it repeats buyer_kpp"));
        } else if seller == buyer && !has_base(FieldKind::BuyerKpp) {
            fused.remove(&FieldKind::BuyerKpp);
            warnings.push(format!("buyer_kpp {buyer} ignored: it repeats seller_kpp"));
        }
    }
}

struct ChosenField {
    value: String,
    valid: Option<bool>,
    votes: u32,
    block_index: usize,
}

fn fuse_tax_id(
    kind: FieldKind,
    group: &[&FieldCandidateEntry],
    base: &FieldCandidateEntry,
    warnings: &mut Vec<String>,
) -> (ChosenField, Confidence) {
    let valid: Vec<&FieldCandidateEntry> = group
        .iter()
        .copied()
        .filter(|entry| entry.hit.valid == Some(true))
        .collect();
    if valid.is_empty() {
        warnings.push(format!(
            "{}: no candidate passed the checksum; original kept",
            kind
        ));
        return (
            ChosenField {
                value: base.hit.value.clone(),
                valid: base.hit.valid,
                votes: 1,
                block_index: base.hit.block_index,
            },
            Confidence::Low,
        );
    }
    let mut counts: BTreeMap<String, (u32, &FieldCandidateEntry)> = BTreeMap::new();
    for entry in &valid {
        let key = entry.hit.normalized.clone();
        let counter = counts.entry(key).or_insert((0, entry));
        counter.0 += 1;
    }
    let (best_key, (best_votes, best_entry)) = counts
        .iter()
        .max_by_key(|(_, (votes, _))| *votes)
        .map(|(key, value)| (key.clone(), *value))
        .unwrap();
    let base_valid = base.hit.valid == Some(true);
    let all_same = counts.len() == 1;
    if !all_same && !base_valid {
        warnings.push(format!(
            "{}: several valid tax ids disagree; best-supported candidate used",
            kind
        ));
        return (
            ChosenField {
                value: best_entry.hit.value.clone(),
                valid: best_entry.hit.valid,
                votes: best_votes,
                block_index: best_entry.hit.block_index,
            },
            Confidence::Medium,
        );
    }
    if !all_same && base_valid && base.hit.normalized != best_key {
        warnings.push(format!(
            "{}: header and detail candidates disagree; original kept",
            kind
        ));
        return (
            ChosenField {
                value: base.hit.value.clone(),
                valid: base.hit.valid,
                votes: 1,
                block_index: base.hit.block_index,
            },
            Confidence::Low,
        );
    }
    let confidence = if all_same && base_valid {
        Confidence::High
    } else {
        Confidence::Medium
    };
    (
        ChosenField {
            value: best_entry.hit.value.clone(),
            valid: best_entry.hit.valid,
            votes: best_votes,
            block_index: best_entry.hit.block_index,
        },
        confidence,
    )
}

fn fuse_text_field(
    kind: FieldKind,
    group: &[&FieldCandidateEntry],
    base: &FieldCandidateEntry,
    warnings: &mut Vec<String>,
) -> (ChosenField, Confidence) {
    let keys: Vec<String> = group
        .iter()
        .map(|entry| entry.hit.normalized.clone())
        .collect();
    let base_key = base.hit.normalized.clone();
    let (chosen_key, confidence) = vote_key(&keys, &base_key);
    if confidence == Confidence::Low
        && group
            .iter()
            .any(|entry| entry.hit.normalized != base.hit.normalized)
    {
        warnings.push(format!("{}: scales disagree; original kept", kind));
    }
    let chosen = group
        .iter()
        .find(|entry| entry.hit.normalized == chosen_key && entry.hit.normalized == base_key)
        .or_else(|| {
            group
                .iter()
                .find(|entry| entry.hit.normalized == chosen_key)
        })
        .unwrap_or(&base);
    let value_entry = if confidence == Confidence::Low {
        base
    } else {
        chosen
    };
    let votes = group
        .iter()
        .filter(|entry| entry.hit.normalized == value_entry.hit.normalized)
        .count() as u32;
    (
        ChosenField {
            value: value_entry.hit.value.clone(),
            valid: value_entry.hit.valid,
            votes,
            block_index: value_entry.hit.block_index,
        },
        confidence,
    )
}

/// Fuse extracted field maps from multiple scales.
pub fn fuse_extracted_fields(
    base: &ExtractedFields,
    details: &[ExtractedFields],
    scales: &[(u32, String)],
) -> (BTreeMap<FieldKind, FusedField>, Vec<String>) {
    let mut entries = Vec::new();
    for (kind, hit) in base {
        entries.push(FieldCandidateEntry {
            kind: *kind,
            hit: hit.clone(),
            scale: 0,
            source: "base".to_string(),
        });
    }
    for (fields, (scale, source)) in details.iter().zip(scales.iter()) {
        for (kind, hit) in fields {
            entries.push(FieldCandidateEntry {
                kind: *kind,
                hit: hit.clone(),
                scale: *scale,
                source: source.clone(),
            });
        }
    }
    fuse_fields(&entries)
}

/// Align a taller candidate to the reference by dropping an extra leading or
/// trailing row. The model sometimes repeats a header row at higher scales.
fn align_to_reference(
    candidate: &TableGrid,
    reference: &TableGrid,
    header_rows: usize,
) -> Option<TableGrid> {
    if candidate.width() != reference.width() || candidate.height() < reference.height() {
        return None;
    }
    let rows = reference.height();
    let start_limit = candidate.height() - rows;
    let mut best: Option<(usize, f64)> = None;
    for start in 0..=start_limit {
        let score = window_score(candidate, start, reference, header_rows);
        if best.map(|(_, current)| score > current).unwrap_or(true) {
            best = Some((start, score));
        }
    }
    let (start, score) = best?;
    if score < 0.55 {
        return None;
    }
    Some(TableGrid {
        rows: candidate.rows[start..start + rows].to_vec(),
    })
}

fn window_score(
    candidate: &TableGrid,
    start: usize,
    reference: &TableGrid,
    header_rows: usize,
) -> f64 {
    let mut total = 0.0;
    let mut weight = 0.0;
    for row in 0..reference.height() {
        let row_weight = if row >= header_rows { 4.0 } else { 1.0 };
        for column in 0..reference.width() {
            let left = normalize_cell_text(reference.cell_text(row, column)).to_lowercase();
            let right =
                normalize_cell_text(candidate.cell_text(start + row, column)).to_lowercase();
            if left.is_empty() && right.is_empty() {
                continue;
            }
            total += row_weight * similarity(&left, &right);
            weight += row_weight;
        }
    }
    if weight == 0.0 {
        0.0
    } else {
        total / weight
    }
}

fn vote_key(keys: &[String], base_key: &str) -> (String, Confidence) {
    if keys.is_empty() {
        return (base_key.to_string(), Confidence::Low);
    }
    let mut counts: BTreeMap<&str, u32> = BTreeMap::new();
    for key in keys {
        *counts.entry(key.as_str()).or_default() += 1;
    }
    let all_same = counts.len() == 1;
    if all_same {
        return (keys[0].clone(), Confidence::High);
    }
    let (majority_key, majority_votes) = counts
        .iter()
        .max_by_key(|(_, votes)| **votes)
        .map(|(key, votes)| (*key, *votes))
        .unwrap();
    if majority_votes >= 2 && majority_key == base_key {
        let confidence = if majority_votes as usize == keys.len() {
            Confidence::High
        } else {
            Confidence::Medium
        };
        return (base_key.to_string(), confidence);
    }
    if majority_votes >= 2 && majority_key != base_key {
        return (base_key.to_string(), Confidence::Low);
    }
    // No majority: medoid, but never override the base on a tie.
    let medoid = medoid_key(keys, base_key);
    if medoid == base_key && keys.len() >= 3 {
        (base_key.to_string(), Confidence::Medium)
    } else {
        (base_key.to_string(), Confidence::Low)
    }
}

fn medoid_key(keys: &[String], base_key: &str) -> String {
    let mut best = base_key.to_string();
    let mut best_score = f64::MIN;
    for key in keys {
        let mut score = 0.0;
        for other in keys {
            score += similarity(key, other);
        }
        if key == base_key {
            score += 0.001; // deterministic tie-break towards the base
        }
        if score > best_score {
            best_score = score;
            best = key.clone();
        }
    }
    best
}

fn similarity(left: &str, right: &str) -> f64 {
    if left == right {
        return 1.0;
    }
    let left: Vec<char> = left.chars().collect();
    let right: Vec<char> = right.chars().collect();
    let longest = left.len().max(right.len());
    if longest == 0 {
        return 1.0;
    }
    let distance = levenshtein(&left, &right);
    1.0 - distance as f64 / longest as f64
}

fn levenshtein(left: &[char], right: &[char]) -> usize {
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    let mut current = vec![0usize; right.len() + 1];
    for (i, left_char) in left.iter().enumerate() {
        current[0] = i + 1;
        for (j, right_char) in right.iter().enumerate() {
            let substitution = previous[j] + usize::from(left_char != right_char);
            current[j + 1] = (previous[j + 1] + 1).min(current[j] + 1).min(substitution);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[right.len()]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CellKind {
    Text,
    Code,
    Name,
    Quantity,
    Money,
    Rate,
}

impl CellKind {
    fn is_numeric(self) -> bool {
        matches!(self, CellKind::Quantity | CellKind::Money | CellKind::Rate)
    }
}

fn cell_kind(columns: Option<&TableColumns>, column: usize) -> CellKind {
    let Some(columns) = columns else {
        return CellKind::Text;
    };
    if columns.code == Some(column) {
        CellKind::Code
    } else if columns.name == Some(column) {
        CellKind::Name
    } else if columns.quantity == Some(column) {
        CellKind::Quantity
    } else if columns.price == Some(column)
        || columns.total == Some(column)
        || columns.vat_amount == Some(column)
        || columns.total_with_vat == Some(column)
    {
        CellKind::Money
    } else if columns.vat_rate == Some(column) {
        CellKind::Rate
    } else {
        CellKind::Text
    }
}

fn cell_key(kind: CellKind, text: &str) -> String {
    match kind {
        CellKind::Quantity => parse_quantity_milli(text)
            .map(|value| format!("q:{}", value.milli))
            .unwrap_or_else(|| text_key(text)),
        CellKind::Money => parse_money_kopecks(text)
            .map(|value| format!("m:{value}"))
            .unwrap_or_else(|| text_key(text)),
        CellKind::Rate => parse_rate_hundredths(text)
            .map(|value| format!("r:{value}"))
            .unwrap_or_else(|| text_key(text)),
        CellKind::Text | CellKind::Code | CellKind::Name => text_key(text),
    }
}

/// Formatting-insensitive comparison key: case, quotes, dashes, punctuation
/// and line breaks are ignored; placeholders normalize to an empty key.
fn text_key(text: &str) -> String {
    let normalized = normalize_cell_text(text).to_lowercase().replace('ё', "е");
    let compact = normalized
        .trim_matches(|ch: char| matches!(ch, '-' | '—' | '–' | 'x' | 'х' | '.' | ' '))
        .to_string();
    if compact.is_empty() {
        return "t:".to_string();
    }
    let filtered: String = compact.chars().filter(|ch| ch.is_alphanumeric()).collect();
    format!("t:{filtered}")
}

struct SolverOutcome {
    cells_changed: usize,
    warnings: Vec<String>,
}

fn solve_rows(
    candidates: &[&TableGrid],
    reference: &TableGrid,
    fused: &mut TableGrid,
    columns: &TableColumns,
    confidence: &mut [Vec<Confidence>],
) -> SolverOutcome {
    let mut cells_changed = 0usize;
    let mut warnings = Vec::new();
    let mut data_row = 0usize;

    for row in columns.header_rows..reference.height() {
        let first = first_text(reference, row);
        if first.to_lowercase().contains("всего") || first.to_lowercase().contains("итого")
        {
            continue;
        }
        let has_data = [
            columns.quantity,
            columns.price,
            columns.total,
            columns.vat_amount,
            columns.total_with_vat,
        ]
        .into_iter()
        .flatten()
        .any(|column| !reference.cell_text(row, column).trim().is_empty());
        if !has_data {
            continue;
        }
        data_row += 1;

        let quantity = pool(candidates, row, columns.quantity, CellKind::Quantity);
        let price = pool(candidates, row, columns.price, CellKind::Money);
        let total = pool(candidates, row, columns.total, CellKind::Money);
        let vat = pool(candidates, row, columns.vat_amount, CellKind::Money);
        let with_vat = pool(candidates, row, columns.total_with_vat, CellKind::Money);
        let rate = pool(candidates, row, columns.vat_rate, CellKind::Rate);

        let base_quantity = base_value(reference, row, columns.quantity, CellKind::Quantity);
        let base_price = base_value(reference, row, columns.price, CellKind::Money);
        let base_total = base_value(reference, row, columns.total, CellKind::Money);
        let base_vat = base_value(reference, row, columns.vat_amount, CellKind::Money);
        let base_with_vat = base_value(reference, row, columns.total_with_vat, CellKind::Money);

        let mut best: Option<Assignment> = None;
        for q in options(&quantity) {
            for p in options(&price) {
                for t in options(&total) {
                    for v in options(&vat) {
                        for w in options(&with_vat) {
                            for r in options(&rate) {
                                let assignment = Assignment {
                                    quantity: q,
                                    price: p,
                                    total: t,
                                    vat: v,
                                    with_vat: w,
                                    rate: r,
                                    checked: 0,
                                    satisfied: 0,
                                    score_value: 0,
                                };
                                let score = assignment.score(
                                    &quantity,
                                    &price,
                                    &total,
                                    &vat,
                                    &with_vat,
                                    &rate,
                                    &base_quantity,
                                    &base_price,
                                    &base_total,
                                    &base_vat,
                                    &base_with_vat,
                                );
                                if best
                                    .as_ref()
                                    .map(|current| score.total > current.score_value)
                                    .unwrap_or(true)
                                {
                                    best = Some(Assignment {
                                        checked: score.checked,
                                        satisfied: score.satisfied,
                                        score_value: score.total,
                                        ..assignment
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }

        let Some(best) = best else {
            continue;
        };
        let base_satisfies = evaluate(
            &base_quantity,
            &base_price,
            &base_total,
            &base_vat,
            &base_with_vat,
            options(&rate).first().and_then(|value| *value),
        );
        if best.checked > 0 && best.satisfied == best.checked {
            if assignment_matches_base(
                &best,
                &base_quantity,
                &base_price,
                &base_total,
                &base_vat,
                &base_with_vat,
            ) {
                mark_numeric(row, columns, confidence, Confidence::Medium);
            } else {
                let changed = apply_assignment(
                    fused,
                    row,
                    columns,
                    &best,
                    &base_quantity,
                    &base_price,
                    &base_total,
                    &base_vat,
                    &base_with_vat,
                );
                if changed > 0 {
                    cells_changed += changed;
                    mark_numeric(row, columns, confidence, Confidence::Medium);
                }
            }
        } else if base_satisfies.checked > 0 && base_satisfies.satisfied == base_satisfies.checked {
            mark_numeric(row, columns, confidence, Confidence::Medium);
        } else {
            warnings.push(format!(
                "table row {data_row}: no arithmetic solution; kept best candidate"
            ));
        }
    }

    SolverOutcome {
        cells_changed,
        warnings,
    }
}

fn options<T>(pool: &[T]) -> Vec<Option<&T>> {
    if pool.is_empty() {
        vec![None]
    } else {
        pool.iter().map(Some).collect()
    }
}

fn pool(
    candidates: &[&TableGrid],
    row: usize,
    column: Option<usize>,
    kind: CellKind,
) -> Vec<(i64, String)> {
    let Some(column) = column else {
        return Vec::new();
    };
    let mut values = Vec::new();
    for grid in candidates {
        let text = grid.cell_text(row, column);
        if kind == CellKind::Quantity {
            for value in quantity_variants(text) {
                values.push((value, text.to_string()));
            }
        } else {
            let parsed = match kind {
                CellKind::Money => parse_money_kopecks(text),
                CellKind::Rate => parse_rate_hundredths(text),
                _ => None,
            };
            if let Some(value) = parsed {
                values.push((value, text.to_string()));
            }
        }
    }
    values
}

fn base_value(
    grid: &TableGrid,
    row: usize,
    column: Option<usize>,
    kind: CellKind,
) -> Option<(i64, String)> {
    let column = column?;
    let text = grid.cell_text(row, column);
    let value = match kind {
        CellKind::Quantity => parse_quantity_milli(text).map(|value| value.milli),
        CellKind::Money => parse_money_kopecks(text),
        CellKind::Rate => parse_rate_hundredths(text),
        CellKind::Text | CellKind::Code | CellKind::Name => None,
    }?;
    Some((value, text.to_string()))
}

fn first_text(grid: &TableGrid, row: usize) -> String {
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

#[derive(Debug, Clone)]
struct Assignment<'a> {
    quantity: Option<&'a (i64, String)>,
    price: Option<&'a (i64, String)>,
    total: Option<&'a (i64, String)>,
    vat: Option<&'a (i64, String)>,
    with_vat: Option<&'a (i64, String)>,
    rate: Option<&'a (i64, String)>,
    checked: i32,
    satisfied: i32,
    score_value: i32,
}

impl<'a> Assignment<'a> {
    fn value(&self, slot: Option<&'a (i64, String)>) -> Option<i64> {
        slot.map(|(value, _)| *value)
    }

    fn score(
        &self,
        quantity_pool: &[(i64, String)],
        price_pool: &[(i64, String)],
        total_pool: &[(i64, String)],
        vat_pool: &[(i64, String)],
        with_vat_pool: &[(i64, String)],
        rate_pool: &[(i64, String)],
        base_quantity: &Option<(i64, String)>,
        base_price: &Option<(i64, String)>,
        base_total: &Option<(i64, String)>,
        base_vat: &Option<(i64, String)>,
        base_with_vat: &Option<(i64, String)>,
    ) -> AssignmentScore {
        let mut checked = 0i32;
        let mut satisfied = 0i32;
        let q = self.value(self.quantity);
        let p = self.value(self.price);
        let t = self.value(self.total);
        let v = self.value(self.vat);
        let w = self.value(self.with_vat);
        let r = self.value(self.rate);
        if let (Some(q), Some(p), Some(t)) = (q, p, t) {
            checked += 1;
            if ((q as i128 * p as i128) / 1000 - t as i128).unsigned_abs() <= 2 {
                satisfied += 1;
            }
        }
        if let (Some(t), Some(r), Some(v)) = (t, r, v) {
            checked += 1;
            if ((t as i128 * r as i128) / 10_000 - v as i128).unsigned_abs() <= 2 {
                satisfied += 1;
            }
        }
        if let (Some(t), Some(v), Some(w)) = (t, v, w) {
            checked += 1;
            if ((t as i128 + v as i128) - w as i128).unsigned_abs() <= 2 {
                satisfied += 1;
            }
        }
        let mut votes = 0i32;
        votes += vote_count(quantity_pool, q);
        votes += vote_count(price_pool, p);
        votes += vote_count(total_pool, t);
        votes += vote_count(vat_pool, v);
        votes += vote_count(with_vat_pool, w);
        votes += vote_count(rate_pool, r);
        let base_bonus = if q == base_quantity.as_ref().map(|(v, _)| *v)
            && p == base_price.as_ref().map(|(v, _)| *v)
            && t == base_total.as_ref().map(|(v, _)| *v)
            && v == base_vat.as_ref().map(|(v, _)| *v)
            && w == base_with_vat.as_ref().map(|(v, _)| *v)
        {
            5
        } else {
            0
        };
        AssignmentScore {
            checked,
            satisfied,
            total: satisfied * 100 - (checked - satisfied) * 50 + votes + base_bonus,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct AssignmentScore {
    checked: i32,
    satisfied: i32,
    total: i32,
}

fn vote_count(pool: &[(i64, String)], value: Option<i64>) -> i32 {
    let Some(value) = value else {
        return 0;
    };
    pool.iter()
        .filter(|(candidate, _)| *candidate == value)
        .count() as i32
}

fn evaluate(
    quantity: &Option<(i64, String)>,
    price: &Option<(i64, String)>,
    total: &Option<(i64, String)>,
    vat: &Option<(i64, String)>,
    with_vat: &Option<(i64, String)>,
    rate: Option<&(i64, String)>,
) -> AssignmentScore {
    let assignment = Assignment {
        quantity: quantity.as_ref(),
        price: price.as_ref(),
        total: total.as_ref(),
        vat: vat.as_ref(),
        with_vat: with_vat.as_ref(),
        rate,
        checked: 0,
        satisfied: 0,
        score_value: 0,
    };
    let score = assignment.score(
        &[],
        &[],
        &[],
        &[],
        &[],
        &[],
        &None,
        &None,
        &None,
        &None,
        &None,
    );
    AssignmentScore {
        checked: score.checked,
        satisfied: score.satisfied,
        total: score.total,
    }
}

fn assignment_matches_base(
    assignment: &Assignment<'_>,
    quantity: &Option<(i64, String)>,
    price: &Option<(i64, String)>,
    total: &Option<(i64, String)>,
    vat: &Option<(i64, String)>,
    with_vat: &Option<(i64, String)>,
) -> bool {
    let same = |slot: &Option<&(i64, String)>, base: &Option<(i64, String)>| match (slot, base) {
        (Some((value, _)), Some((base_value, _))) => value == base_value,
        (None, None) => true,
        _ => false,
    };
    same(&assignment.quantity, quantity)
        && same(&assignment.price, price)
        && same(&assignment.total, total)
        && same(&assignment.vat, vat)
        && same(&assignment.with_vat, with_vat)
}

fn apply_assignment(
    fused: &mut TableGrid,
    row: usize,
    columns: &TableColumns,
    assignment: &Assignment<'_>,
    base_quantity: &Option<(i64, String)>,
    base_price: &Option<(i64, String)>,
    base_total: &Option<(i64, String)>,
    base_vat: &Option<(i64, String)>,
    base_with_vat: &Option<(i64, String)>,
) -> usize {
    let mut changed = 0;
    let cells = [
        (columns.quantity, assignment.quantity, base_quantity),
        (columns.price, assignment.price, base_price),
        (columns.total, assignment.total, base_total),
        (columns.vat_amount, assignment.vat, base_vat),
        (columns.total_with_vat, assignment.with_vat, base_with_vat),
    ];
    for (column, chosen, base) in cells {
        let (Some(column), Some((chosen_value, text))) = (column, chosen) else {
            continue;
        };
        let base_value = base.as_ref().map(|(value, _)| value);
        if Some(chosen_value) != base_value {
            if let Some(cell) = fused.rows[row][column].as_mut() {
                cell.text = text.clone();
                changed += 1;
            }
        }
    }
    changed
}

fn mark_numeric(
    row: usize,
    columns: &TableColumns,
    confidence: &mut [Vec<Confidence>],
    value: Confidence,
) {
    for column in [
        columns.quantity,
        columns.price,
        columns.total,
        columns.vat_amount,
        columns.total_with_vat,
        columns.vat_rate,
    ]
    .into_iter()
    .flatten()
    {
        if let Some(cell) = confidence.get_mut(row).and_then(|row| row.get_mut(column)) {
            if *cell == Confidence::Low {
                *cell = value;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::html_table_grid;

    const TABLE: &str = r#"<table>
        <tr><th>Код товара</th><th>Наименование</th><th>Количество</th><th>Цена</th><th>Стоимость без налога</th><th>Налоговая ставка</th><th>Сумма налога</th><th>Стоимость с налогом</th></tr>
        <tr><td>00-00000091</td><td>Услуга</td><td>1,000</td><td>601 505.00</td><td>601 505.00</td><td>5%</td><td>30 075.25</td><td>631 580.25</td></tr>
    </table>"#;

    fn candidate(html: &str, scale: u32, source: &str) -> TableCandidate {
        TableCandidate {
            grid: html_table_grid(html).unwrap(),
            scale,
            source: source.to_string(),
        }
    }

    #[test]
    fn one_bad_digit_is_outvoted_by_two_good_scales() {
        let bad = TABLE.replace("00-00000091", "00-00030031");
        let candidates = vec![
            candidate(TABLE, 0, "base"),
            candidate(&bad, 384, "detail"),
            candidate(TABLE, 576, "detail"),
        ];
        let fused = fuse_tables(&candidates).unwrap();
        assert_eq!(fused.grid.cell_text(1, 0), "00-00000091");
        assert!(fused.confidence != Confidence::Low, "{fused:?}");
        assert_eq!(fused.cells_changed, 0);
    }

    #[test]
    fn an_extra_header_row_is_aligned_before_voting() {
        let extra_row = "<tr><th>1</th><th>2</th><th>3</th><th>4</th><th>5</th><th>6</th><th>7</th><th>8</th></tr>";
        let taller = TABLE.replace("<table>", &format!("<table>{extra_row}"));
        let candidates = vec![
            candidate(TABLE, 0, "base"),
            candidate(&taller, 384, "detail"),
            candidate(TABLE, 576, "detail"),
        ];
        let fused = fuse_tables(&candidates).unwrap();
        assert_eq!(fused.grid.height(), 2);
        assert_eq!(fused.grid.cell_text(1, 0), "00-00000091");
        assert!(
            !fused
                .warnings
                .iter()
                .any(|warning| warning.contains("ignored")),
            "{:?}",
            fused.warnings
        );
    }

    #[test]
    fn two_disagreeing_scales_keep_the_base_without_low_confidence() {
        let bad = TABLE.replace("00-00000091", "00-00030031");
        let candidates = vec![candidate(TABLE, 0, "base"), candidate(&bad, 384, "detail")];
        let fused = fuse_tables(&candidates).unwrap();
        assert_eq!(fused.grid.cell_text(1, 0), "00-00000091");
        assert_eq!(fused.confidence, Confidence::Medium);
        assert_eq!(fused.cells_changed, 0);
        assert!(fused
            .notes
            .iter()
            .any(|note| note.contains("base already matches")));
        assert!(!fused
            .warnings
            .iter()
            .any(|warning| warning.contains("low confidence")));
    }

    #[test]
    fn header_label_differences_do_not_lower_confidence() {
        let changed_headers = TABLE
            .replace("<th>Наименование</th>", "<th>Наименование товара</th>")
            .replace("<th>Количество</th>", "<th>Кол-во</th>");
        let candidates = vec![
            candidate(TABLE, 0, "base"),
            candidate(&changed_headers, 384, "detail"),
            candidate(TABLE, 576, "detail"),
        ];
        let fused = fuse_tables(&candidates).unwrap();
        assert_eq!(fused.confidence, Confidence::High, "{fused:?}");
        assert_eq!(fused.cells_changed, 0);
        assert!(fused.warnings.is_empty(), "{:?}", fused.warnings);
        assert!(fused
            .notes
            .iter()
            .any(|note| note.contains("base already matches")));
    }

    #[test]
    fn an_extra_totals_row_is_ignored_after_alignment() {
        let totals = r#"<tr><td colspan="4">Всего к оплате</td><td>601 505.00</td><td></td><td>30 075.25</td><td>631 580.25</td></tr>"#;
        let taller = TABLE.replace("</table>", &format!("{totals}</table>"));
        let candidates = vec![
            candidate(TABLE, 0, "base"),
            candidate(&taller, 384, "detail"),
            candidate(TABLE, 576, "detail"),
        ];
        let fused = fuse_tables(&candidates).unwrap();
        assert_eq!(fused.grid.height(), 2);
        assert_eq!(fused.confidence, Confidence::High, "{fused:?}");
        assert!(!fused
            .warnings
            .iter()
            .any(|warning| warning.contains("ignored")));
    }

    #[test]
    fn a_two_of_three_numeric_vote_is_applied() {
        let wrong_price = TABLE.replacen(
            "<td>601 505.00</td><td>601 505.00</td>",
            "<td>601 505.99</td><td>601 505.00</td>",
            1,
        );
        let candidates = vec![
            candidate(&wrong_price, 0, "base"),
            candidate(TABLE, 384, "detail"),
            candidate(TABLE, 576, "detail"),
        ];
        let fused = fuse_tables(&candidates).unwrap();
        assert_eq!(fused.grid.cell_text(1, 3), "601 505.00");
        assert!(fused.cells_changed >= 1);
        assert!(fused.arithmetic_pass);
        assert_ne!(fused.confidence, Confidence::Low, "{fused:?}");
    }

    #[test]
    fn a_genuine_critical_change_with_failed_arithmetic_is_low() {
        let wrong_total = TABLE.replace("<td>631 580.25</td>", "<td>631 580.35</td>");
        let candidates = vec![
            candidate(TABLE, 0, "base"),
            candidate(&wrong_total, 384, "detail"),
            candidate(&wrong_total, 576, "detail"),
        ];
        let fused = fuse_tables(&candidates).unwrap();
        assert_eq!(fused.grid.cell_text(1, 7), "631 580.35");
        assert!(!fused.arithmetic_pass);
        assert_eq!(fused.confidence, Confidence::Low);
        assert!(fused
            .warnings
            .iter()
            .any(|warning| warning.contains("arithmetic")));
    }

    #[test]
    fn arithmetic_solver_repairs_a_number_when_two_scales_disagree() {
        let wrong_total = TABLE.replace("<td>631 580.25</td>", "<td>631 580.35</td>");
        // Two candidates differ; the reference has the wrong total but the
        // quantity × price equation proves the other value.
        let candidates = vec![
            candidate(&wrong_total, 0, "base"),
            candidate(TABLE, 384, "detail"),
        ];
        let fused = fuse_tables(&candidates).unwrap();
        assert_eq!(
            fused.grid.cell_text(1, 7),
            "631 580.25",
            "solver must select the arithmetically consistent total"
        );
        assert!(fused.cells_changed >= 1);
    }

    #[test]
    fn unsolvable_row_keeps_the_best_candidate_and_warns() {
        let base = TABLE.replace(
            "<td>601 505.00</td><td>5%</td>",
            "<td>601 505.10</td><td>5%</td>",
        );
        let detail = TABLE.replace(
            "<td>601 505.00</td><td>5%</td>",
            "<td>601 505.20</td><td>5%</td>",
        );
        let candidates = vec![
            candidate(&base, 0, "base"),
            candidate(&detail, 384, "detail"),
        ];
        let fused = fuse_tables(&candidates).unwrap();
        assert_eq!(fused.confidence, Confidence::Low);
        assert!(
            fused
                .warnings
                .iter()
                .any(|warning| warning.contains("arithmetic") || warning.contains("low")),
            "{:?}",
            fused.warnings
        );
        assert_eq!(fused.grid.cell_text(1, 4), "601 505.10");
    }

    #[test]
    fn header_tax_ids_are_filtered_by_checksum() {
        let hit = |value: &str| FieldHit {
            value: value.to_string(),
            normalized: value.to_string(),
            block_index: 0,
            valid: Some(crate::quality::inn_valid(value)),
        };
        let entries = vec![
            FieldCandidateEntry {
                kind: FieldKind::SellerInn,
                hit: hit("7701304586"),
                scale: 0,
                source: "base".to_string(),
            },
            FieldCandidateEntry {
                kind: FieldKind::SellerInn,
                hit: hit("7701304585"),
                scale: 384,
                source: "detail".to_string(),
            },
            FieldCandidateEntry {
                kind: FieldKind::SellerInn,
                hit: hit("7701304585"),
                scale: 576,
                source: "detail".to_string(),
            },
        ];
        let (fused, warnings) = fuse_fields(&entries);
        let seller = &fused[&FieldKind::SellerInn];
        assert_eq!(seller.value, "7701304585");
        assert_eq!(seller.valid, Some(true));
        assert_eq!(seller.confidence, Confidence::Medium);
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn detail_only_kpp_is_dropped_for_a_twelve_digit_entrepreneur() {
        let hit = |kind: FieldKind, value: &str| FieldHit {
            value: value.to_string(),
            normalized: crate::quality::normalize_field(kind, value),
            block_index: 0,
            valid: Some(crate::quality::inn::inn_valid(value)),
        };
        let entries = vec![
            FieldCandidateEntry {
                kind: FieldKind::SellerInn,
                hit: hit(FieldKind::SellerInn, "381806162946"),
                scale: 0,
                source: "base".to_string(),
            },
            FieldCandidateEntry {
                kind: FieldKind::BuyerKpp,
                hit: FieldHit {
                    value: "380843001".to_string(),
                    normalized: "380843001".to_string(),
                    block_index: 0,
                    valid: Some(true),
                },
                scale: 0,
                source: "base".to_string(),
            },
            FieldCandidateEntry {
                kind: FieldKind::SellerKpp,
                hit: FieldHit {
                    value: "380843001".to_string(),
                    normalized: "380843001".to_string(),
                    block_index: 0,
                    valid: Some(true),
                },
                scale: 384,
                source: "detail".to_string(),
            },
        ];
        let (fused, warnings) = fuse_fields(&entries);
        assert!(!fused.contains_key(&FieldKind::SellerKpp));
        assert!(warnings
            .iter()
            .any(|warning| warning.contains("12-digit INN")));
    }

    #[test]
    fn header_name_disagreement_keeps_the_original() {
        let hit = |value: &str| FieldHit {
            value: value.to_string(),
            normalized: crate::quality::normalize_field(FieldKind::SellerName, value),
            block_index: 0,
            valid: None,
        };
        let entries = vec![
            FieldCandidateEntry {
                kind: FieldKind::SellerName,
                hit: hit("ООО \"Ромашка\""),
                scale: 0,
                source: "base".to_string(),
            },
            FieldCandidateEntry {
                kind: FieldKind::SellerName,
                hit: hit("ООО \"Ромашнк\""),
                scale: 384,
                source: "detail".to_string(),
            },
        ];
        let (fused, warnings) = fuse_fields(&entries);
        assert_eq!(fused[&FieldKind::SellerName].value, "ООО \"Ромашка\"");
        assert_eq!(fused[&FieldKind::SellerName].confidence, Confidence::Low);
        assert!(warnings.iter().any(|warning| warning.contains("disagree")));
    }

    #[test]
    fn medoid_levenshtein_is_sane() {
        assert_eq!(similarity("abc", "abc"), 1.0);
        assert!(similarity("abc", "abd") > 0.6);
        assert!(similarity("abc", "xyz") < 0.2);
    }
}
