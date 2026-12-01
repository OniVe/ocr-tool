//! Header/requisite extraction from parsed layout blocks.
//!
//! Extraction is label-first (the label and its value are often separate
//! layout blocks), then falls back to document-wide patterns. Every hit keeps
//! the source block index so the detail pass can rewrite a value in place only
//! when the mapping is unambiguous.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::Regex;

use crate::layout::LayoutBlock;

use super::date::find_date;
use super::inn::{kpp_valid, normalize_tax_id};

/// A header field the quality pass understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FieldKind {
    SellerName,
    SellerInn,
    SellerKpp,
    BuyerName,
    BuyerInn,
    BuyerKpp,
    InvoiceNumber,
    InvoiceDate,
    BasisNumber,
    BasisDate,
    Currency,
    ShipmentDate,
    ReceiptDate,
}

impl FieldKind {
    pub fn as_str(self) -> &'static str {
        match self {
            FieldKind::SellerName => "seller_name",
            FieldKind::SellerInn => "seller_inn",
            FieldKind::SellerKpp => "seller_kpp",
            FieldKind::BuyerName => "buyer_name",
            FieldKind::BuyerInn => "buyer_inn",
            FieldKind::BuyerKpp => "buyer_kpp",
            FieldKind::InvoiceNumber => "invoice_number",
            FieldKind::InvoiceDate => "invoice_date",
            FieldKind::BasisNumber => "basis_number",
            FieldKind::BasisDate => "basis_date",
            FieldKind::Currency => "currency",
            FieldKind::ShipmentDate => "shipment_date",
            FieldKind::ReceiptDate => "receipt_date",
        }
    }

    pub fn is_tax_id(self) -> bool {
        matches!(
            self,
            FieldKind::SellerInn | FieldKind::SellerKpp | FieldKind::BuyerInn | FieldKind::BuyerKpp
        )
    }

    pub fn is_date(self) -> bool {
        matches!(
            self,
            FieldKind::InvoiceDate
                | FieldKind::BasisDate
                | FieldKind::ShipmentDate
                | FieldKind::ReceiptDate
        )
    }
}

impl std::fmt::Display for FieldKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One extracted field value and where it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldHit {
    pub value: String,
    pub normalized: String,
    pub block_index: usize,
    /// `Some(valid)` only for INN/KPP fields.
    pub valid: Option<bool>,
}

impl FieldHit {
    fn new(kind: FieldKind, value: String, block_index: usize) -> Self {
        let normalized = normalize_field(kind, &value);
        let valid = validity(kind, &value);
        Self {
            value,
            normalized,
            block_index,
            valid,
        }
    }
}

/// All fields found on one page, in stable kind order.
pub type ExtractedFields = BTreeMap<FieldKind, FieldHit>;

/// Extract header/requisite fields from layout blocks.
pub fn extract_fields(blocks: &[LayoutBlock]) -> ExtractedFields {
    let mut fields = ExtractedFields::new();
    extract_tax_ids(blocks, &mut fields);
    extract_names(blocks, &mut fields);
    extract_invoice(blocks, &mut fields);
    extract_basis(blocks, &mut fields);
    extract_currency(blocks, &mut fields);
    extract_result_dates(blocks, &mut fields);
    fields
}

/// Normalized representation used for voting and comparisons.
pub fn normalize_field(kind: FieldKind, value: &str) -> String {
    match kind {
        FieldKind::SellerInn | FieldKind::SellerKpp | FieldKind::BuyerInn | FieldKind::BuyerKpp => {
            normalize_tax_id(value)
        }
        FieldKind::SellerName | FieldKind::BuyerName => normalize_name(value),
        FieldKind::InvoiceDate
        | FieldKind::BasisDate
        | FieldKind::ShipmentDate
        | FieldKind::ReceiptDate => find_date(value)
            .map(|(date, _)| date)
            .unwrap_or_else(|| value.trim().to_string()),
        FieldKind::InvoiceNumber | FieldKind::BasisNumber => normalize_doc_number(value),
        FieldKind::Currency => normalize_currency(value),
    }
}

fn validity(kind: FieldKind, value: &str) -> Option<bool> {
    match kind {
        FieldKind::SellerInn | FieldKind::BuyerInn => Some(super::inn::inn_valid(value)),
        FieldKind::SellerKpp | FieldKind::BuyerKpp => Some(kpp_valid(value)),
        _ => None,
    }
}

fn extract_tax_ids(blocks: &[LayoutBlock], fields: &mut ExtractedFields) {
    let mut assigned: Vec<(FieldKind, FieldHit)> = Vec::new();
    let mut pairs: Vec<(usize, String, String)> = Vec::new();

    for (index, block) in blocks.iter().enumerate() {
        for capture in PAIR_RE.captures_iter(&block.text) {
            let inn = capture.name("inn").map(|m| m.as_str()).unwrap_or_default();
            let kpp = capture.name("kpp").map(|m| m.as_str()).unwrap_or_default();
            if !pairs
                .iter()
                .any(|(_, existing_inn, existing_kpp)| existing_inn == inn && existing_kpp == kpp)
            {
                pairs.push((index, inn.to_string(), kpp.to_string()));
            }
        }
    }

    let mut pair_seller_taken = false;
    for (index, inn, kpp) in &pairs {
        let side = tax_id_side(blocks, *index);
        let kinds = match side {
            Some(FieldKind::BuyerName) => (FieldKind::BuyerInn, FieldKind::BuyerKpp),
            Some(FieldKind::SellerName) => {
                pair_seller_taken = true;
                (FieldKind::SellerInn, FieldKind::SellerKpp)
            }
            _ if !pair_seller_taken => {
                pair_seller_taken = true;
                (FieldKind::SellerInn, FieldKind::SellerKpp)
            }
            _ => (FieldKind::BuyerInn, FieldKind::BuyerKpp),
        };
        if !fields.contains_key(&kinds.0)
            && !assigned.iter().any(|(candidate, _)| *candidate == kinds.0)
        {
            assigned.push((kinds.0, FieldHit::new(kinds.0, inn.clone(), *index)));
        }
        if !fields.contains_key(&kinds.1)
            && !assigned.iter().any(|(candidate, _)| *candidate == kinds.1)
        {
            assigned.push((kinds.1, FieldHit::new(kinds.1, kpp.clone(), *index)));
        }
    }

    // A standalone `ИНН <digits>` or `КПП <digits>` without a pair. Blocks that
    // already contain a pair are handled above; extracting them again would
    // double-count the same value.
    for (index, block) in blocks.iter().enumerate() {
        if PAIR_RE.is_match(&block.text) {
            continue;
        }
        for capture in LABELED_INN_RE.captures_iter(&block.text) {
            let Some(inn_match) = capture.get(1) else {
                continue;
            };
            let inn = inn_match.as_str();
            let side = tax_id_side(blocks, index);
            let kind = if side == Some(FieldKind::BuyerName) {
                FieldKind::BuyerInn
            } else {
                FieldKind::SellerInn
            };
            assigned.push((kind, FieldHit::new(kind, inn.to_string(), index)));
        }
        for capture in LABELED_KPP_RE.captures_iter(&block.text) {
            let Some(kpp_match) = capture.get(1) else {
                continue;
            };
            let kpp = kpp_match.as_str();
            let side = tax_id_side(blocks, index);
            let kind = if side == Some(FieldKind::BuyerName) {
                FieldKind::BuyerKpp
            } else {
                FieldKind::SellerKpp
            };
            assigned.push((kind, FieldHit::new(kind, kpp.to_string(), index)));
        }
    }

    // Unlabeled pairs: the first distinct pair is the seller, the next one the
    // buyer (the usual layout of a Russian invoice). A labeled or standalone
    // INN/KPP already in `assigned` wins.
    let has_kind = |kind: FieldKind| {
        fields.contains_key(&kind) || assigned.iter().any(|(candidate, _)| *candidate == kind)
    };
    let has_seller_inn = has_kind(FieldKind::SellerInn);
    let has_seller_kpp = has_kind(FieldKind::SellerKpp);
    let has_buyer_inn = has_kind(FieldKind::BuyerInn);
    let has_buyer_kpp = has_kind(FieldKind::BuyerKpp);
    let mut order = Vec::new();
    for (_, inn, kpp) in &pairs {
        if !order.iter().any(|(existing_inn, _)| existing_inn == inn) {
            order.push((inn.clone(), kpp.clone()));
        }
    }
    if !has_seller_inn {
        if let Some((inn, kpp)) = order.first() {
            let index = pairs
                .iter()
                .find(|(_, candidate, _)| candidate == inn)
                .map(|(index, _, _)| *index)
                .unwrap_or(0);
            assigned.push((
                FieldKind::SellerInn,
                FieldHit::new(FieldKind::SellerInn, inn.clone(), index),
            ));
            if !has_seller_kpp {
                assigned.push((
                    FieldKind::SellerKpp,
                    FieldHit::new(FieldKind::SellerKpp, kpp.clone(), index),
                ));
            }
        }
    }
    if !has_buyer_inn {
        if let Some((inn, kpp)) = order.get(1) {
            let index = pairs
                .iter()
                .find(|(_, candidate, _)| candidate == inn)
                .map(|(index, _, _)| *index)
                .unwrap_or(0);
            assigned.push((
                FieldKind::BuyerInn,
                FieldHit::new(FieldKind::BuyerInn, inn.clone(), index),
            ));
            if !has_buyer_kpp {
                assigned.push((
                    FieldKind::BuyerKpp,
                    FieldHit::new(FieldKind::BuyerKpp, kpp.clone(), index),
                ));
            }
        }
    }

    for (kind, hit) in assigned {
        match fields.get(&kind) {
            Some(existing) if existing.valid == Some(true) && hit.valid != Some(true) => {}
            Some(_) if hit.valid == Some(true) => {
                fields.insert(kind, hit);
            }
            Some(_) => {}
            None => {
                fields.insert(kind, hit);
            }
        }
    }
}

/// Which side of the invoice a tax id belongs to, using the same block and the
/// two previous blocks as context.
fn tax_id_side(blocks: &[LayoutBlock], index: usize) -> Option<FieldKind> {
    let start = index.saturating_sub(5);
    for candidate in (start..=index).rev() {
        let text = blocks[candidate].text.to_lowercase();
        if text.contains("покупател") {
            return Some(FieldKind::BuyerName);
        }
        if text.contains("продав") || text.contains("поставщик") {
            return Some(FieldKind::SellerName);
        }
    }
    None
}

fn extract_names(blocks: &[LayoutBlock], fields: &mut ExtractedFields) {
    if !fields.contains_key(&FieldKind::SellerName) {
        if let Some(hit) = labeled_name(blocks, &["продавец", "поставщик"]) {
            fields.insert(FieldKind::SellerName, hit);
        }
    }
    if !fields.contains_key(&FieldKind::BuyerName) {
        if let Some(hit) = labeled_name(blocks, &["покупатель"]) {
            fields.insert(FieldKind::BuyerName, hit);
        }
    }

    // The bottom "составитель документа" pair is a reliable fallback.
    let mut composed = Vec::new();
    for (index, block) in blocks.iter().enumerate() {
        let lower = block.text.to_lowercase();
        if lower.contains("составител") {
            for offset in 1..=2 {
                if let Some(next) = blocks.get(index + offset) {
                    if let Some(value) = legal_entity(&next.text) {
                        composed.push((index + offset, value));
                        break;
                    }
                }
            }
        }
    }
    if !fields.contains_key(&FieldKind::SellerName) {
        if let Some((index, value)) = composed.first() {
            fields.insert(
                FieldKind::SellerName,
                FieldHit::new(FieldKind::SellerName, value.clone(), *index),
            );
        }
    }
    if !fields.contains_key(&FieldKind::BuyerName) {
        if let Some((index, value)) = composed.get(1) {
            fields.insert(
                FieldKind::BuyerName,
                FieldHit::new(FieldKind::BuyerName, value.clone(), *index),
            );
        }
    }
}

fn labeled_name(blocks: &[LayoutBlock], labels: &[&str]) -> Option<FieldHit> {
    for (index, block) in blocks.iter().enumerate() {
        let lower = block.text.to_lowercase();
        for label in labels {
            let Some(position) = lower.find(label) else {
                continue;
            };
            // Skip labels that belong to a tax-id line; the name is elsewhere.
            if lower[position..].contains("инн") && lower[position..].contains("кпп") {
                continue;
            }
            let rest = &block.text[position + label.len()..];
            if let Some(value) = legal_entity(rest) {
                return Some(FieldHit::new(FieldKind::SellerName, value, index));
            }
            // Individual entrepreneurs are printed as a person's name without
            // a legal form: `Продавец Москалев Антон Андреевич`.
            let plain = rest
                .trim_matches(|ch: char| ch == ':' || ch == ',' || ch.is_whitespace())
                .trim();
            let lower_plain = plain.to_lowercase();
            if plain.chars().count() >= 5
                && !lower_plain.contains("адрес")
                && !lower_plain.contains("инн")
                && !lower_plain.contains("кпп")
                && plain.split_whitespace().count() >= 2
            {
                return Some(FieldHit::new(
                    FieldKind::SellerName,
                    plain.to_string(),
                    index,
                ));
            }
            for offset in 1..=4 {
                let Some(next) = blocks.get(index + offset) else {
                    break;
                };
                let next_lower = next.text.to_lowercase();
                if next_lower.starts_with("адрес") || next_lower.contains("инн/кпп") {
                    continue;
                }
                if let Some(value) = legal_entity(&next.text) {
                    return Some(FieldHit::new(FieldKind::SellerName, value, index + offset));
                }
            }
        }
    }
    None
}

fn extract_invoice(blocks: &[LayoutBlock], fields: &mut ExtractedFields) {
    let mut candidate: Option<(usize, String, Option<String>)> = None;
    for (index, block) in blocks.iter().enumerate() {
        let lower = block.text.to_lowercase();
        let keyword = lower.contains("счет-фактура")
            || lower.contains("счёт-фактура")
            || lower.contains("универсальный передаточный документ")
            || lower.contains("упд");
        if !keyword {
            continue;
        }
        if lower.contains("постановлен") && !lower.contains("счет-фактура") {
            continue;
        }
        if let Some((number, date)) = number_and_date(&block.text) {
            candidate = Some((index, number, date));
            break;
        }
        // The label block often has no value; the next block starts with
        // `47 от 30 сентября 2026`.
        for offset in 1..=2 {
            let Some(next) = blocks.get(index + offset) else {
                break;
            };
            if let Some((number, date)) = number_and_date(&next.text) {
                candidate = Some((index + offset, number, date));
                break;
            }
        }
        if candidate.is_some() {
            break;
        }
    }

    if candidate.is_none() {
        for (index, block) in blocks.iter().take(12).enumerate() {
            let lower = block.text.to_lowercase();
            if lower.contains("постановлен") || lower.contains("договор") {
                continue;
            }
            if let Some((number, date)) = number_and_date(&block.text) {
                candidate = Some((index, number, date));
                break;
            }
        }
    }

    if let Some((index, number, date)) = candidate {
        fields.insert(
            FieldKind::InvoiceNumber,
            FieldHit::new(FieldKind::InvoiceNumber, number, index),
        );
        if let Some(date) = date {
            fields.insert(
                FieldKind::InvoiceDate,
                FieldHit::new(FieldKind::InvoiceDate, date, index),
            );
        }
    }
}

fn extract_basis(blocks: &[LayoutBlock], fields: &mut ExtractedFields) {
    for (index, block) in blocks.iter().enumerate() {
        if !block.text.to_lowercase().contains("основан") {
            continue;
        }
        for offset in 0..=3 {
            let Some(candidate) = blocks.get(index + offset) else {
                break;
            };
            if let Some((number, date)) = number_and_date(&candidate.text) {
                fields.insert(
                    FieldKind::BasisNumber,
                    FieldHit::new(FieldKind::BasisNumber, number, index + offset),
                );
                if let Some(date) = date {
                    fields.insert(
                        FieldKind::BasisDate,
                        FieldHit::new(FieldKind::BasisDate, date, index + offset),
                    );
                }
                return;
            }
        }
    }
}

fn extract_currency(blocks: &[LayoutBlock], fields: &mut ExtractedFields) {
    for (index, block) in blocks.iter().enumerate() {
        let currency = normalize_currency(&block.text);
        if currency != "UNKNOWN" && has_currency_marker(&block.text) {
            fields.insert(
                FieldKind::Currency,
                FieldHit::new(FieldKind::Currency, currency, index),
            );
            return;
        }
    }
}

fn extract_result_dates(blocks: &[LayoutBlock], fields: &mut ExtractedFields) {
    for (index, block) in blocks.iter().enumerate() {
        let lower = block.text.to_lowercase();
        let kind = if lower.contains("дата отгрузки") || lower.contains("дата передачи")
        {
            Some(FieldKind::ShipmentDate)
        } else if lower.contains("дата получения") || lower.contains("дата приемки")
        {
            Some(FieldKind::ReceiptDate)
        } else {
            None
        };
        let Some(kind) = kind else {
            continue;
        };
        if let Some((date, _)) = find_date(&block.text) {
            fields.insert(kind, FieldHit::new(kind, date, index));
        }
    }
}

fn number_and_date(text: &str) -> Option<(String, Option<String>)> {
    if let Some(capture) = NO_OT_RE.captures(text) {
        let number = capture.get(1)?.as_str().trim().to_string();
        let date = capture
            .get(2)
            .and_then(|value| find_date(value.as_str()))
            .map(|(date, _)| date);
        if !number.is_empty() {
            return Some((number, date));
        }
    }
    if let Some(capture) = BARE_NUMBER_OT_RE.captures(text) {
        let number = capture.get(1)?.as_str().trim().to_string();
        let date = capture
            .get(2)
            .and_then(|value| find_date(value.as_str()))
            .map(|(date, _)| date);
        return Some((number, date));
    }
    None
}

/// Normalize a document number: no spaces, no leading `№`, keep letters/dashes.
pub fn normalize_doc_number(value: &str) -> String {
    let trimmed = value
        .trim()
        .trim_start_matches('№')
        .trim()
        .replace(['\u{a0}', ' '], "");
    trimmed.trim_matches(['-', '—', '–', '.', ',']).to_string()
}

/// Normalize an organization name for comparison (not for display).
pub fn normalize_name(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut last_space = false;
    for ch in value.chars() {
        let mapped = match ch {
            '«' | '»' | '“' | '”' | '„' | '\'' => '"',
            '\u{a0}' | '\u{202f}' | '\t' | '\n' | '\r' => ' ',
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
        out.extend(mapped.to_lowercase());
    }
    out.trim()
        .trim_end_matches(['.', ',', ';'])
        .trim()
        .to_string()
}

fn normalize_currency(value: &str) -> String {
    let lower = value.to_lowercase();
    if lower.contains("руб")
        || lower.contains('₽')
        || lower.contains("rub")
        || lower.contains("643")
    {
        "RUB".to_string()
    } else if lower.contains("доллар") || lower.contains("usd") || lower.contains("840") {
        "USD".to_string()
    } else if lower.contains("евро") || lower.contains("eur") || lower.contains("978") {
        "EUR".to_string()
    } else {
        "UNKNOWN".to_string()
    }
}

fn has_currency_marker(value: &str) -> bool {
    let lower = value.to_lowercase();
    lower.contains("руб")
        || lower.contains('₽')
        || lower.contains("rub")
        || lower.contains("643")
        || lower.contains("доллар")
        || lower.contains("usd")
        || lower.contains("840")
        || lower.contains("евро")
        || lower.contains("eur")
        || lower.contains("978")
}

/// Extract a legal entity from free text, stopping at the usual next label.
fn legal_entity(text: &str) -> Option<String> {
    let forms = [
        "ООО", "ОАО", "ЗАО", "ПАО", "АО", "ИП", "ГУП", "МУП", "ФГУП", "НКО", "АНО",
    ];
    let upper = text.to_uppercase();
    let mut best: Option<usize> = None;
    for form in forms {
        let mut search_from = 0;
        while let Some(relative) = upper[search_from..].find(form) {
            let position = search_from + relative;
            let before_ok = position == 0
                || !upper[..position]
                    .chars()
                    .next_back()
                    .map(|ch| ch.is_alphanumeric())
                    .unwrap_or(false);
            let after = position + form.len();
            let after_ok = after >= upper.len()
                || !upper[after..]
                    .chars()
                    .next()
                    .map(|ch| ch.is_alphanumeric())
                    .unwrap_or(false);
            if before_ok && after_ok {
                best = Some(best.map_or(position, |existing| existing.min(position)));
                break;
            }
            search_from = position + form.len();
        }
    }
    let start = best?;
    let form_len = forms
        .iter()
        .find(|form| upper[start..].starts_with(**form))
        .map(|form| form.len())
        .unwrap_or(3);
    let before = text[..start].trim();
    let after_form = text[start + form_len..].trim();
    let has_after = after_form.chars().any(char::is_alphabetic);
    let has_before = before.chars().filter(|ch| ch.is_alphabetic()).count() >= 2;
    if !has_after && !has_before {
        // A bare `ООО` (the name is in another block) is not a value.
        return None;
    }
    let mut value = if !has_after && has_before {
        // Russian order: `Лесресурс ООО`.
        text.trim().to_string()
    } else {
        text[start..].trim().to_string()
    };
    for marker in [
        " Адрес",
        " адрес",
        " ИНН",
        " инн",
        " КПП",
        " кпп",
        " ОГРН",
        " огрн",
        " Р/С",
        " р/с",
        " БИК",
        " бик",
        ";",
    ] {
        if let Some(position) = value.find(marker) {
            value.truncate(position);
        }
    }
    // An address usually follows the name after a comma, often starting with a
    // postal code. Cut there so the report does not swallow the whole address.
    if let Some(position) = value.char_indices().find_map(|(index, ch)| {
        if ch != ',' {
            return None;
        }
        let rest = value[index + 1..].trim_start();
        rest.chars()
            .next()
            .filter(char::is_ascii_digit)
            .map(|_| index)
    }) {
        value.truncate(position);
    }
    let lower_value = value.to_lowercase();
    for marker in [
        ", россия",
        ", иркутская",
        ", москва",
        ", обл",
        ", г.",
        ", ул",
        ", м.р-н",
        ", рп",
        ", д.",
        ", дом",
    ] {
        if let Some(position) = lower_value.find(marker) {
            value.truncate(position);
        }
    }
    let value = value
        .trim()
        .trim_matches(|ch: char| ch == ',' || ch == ';' || ch == '.')
        .trim()
        .to_string();
    if value.chars().count() < 3 || value.chars().count() > 160 {
        None
    } else {
        Some(value)
    }
}

static PAIR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?P<inn>\d{10,12})\s*/\s*(?P<kpp>\d{9})\b").expect("valid tax pair regex")
});

static LABELED_INN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)ИНН(?:\s*/\s*КПП)?\s*[:№]?\s*\b(\d{10,12})\b")
        .expect("valid labeled INN regex")
});

static LABELED_KPP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)КПП\s*[:№]?\s*(\d{9})(?:[^0-9]|$)").expect("valid labeled KPP regex")
});

static NO_OT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)№\s*([0-9][0-9A-Za-zА-Яа-яЁё./-]{0,30}?)\s+от\s+([^\n]{3,60})")
        .expect("valid number/date regex")
});

static BARE_NUMBER_OT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\s*([0-9][0-9A-Za-zА-Яа-яЁё./-]{0,30}?)\s+от\s+([^\n]{3,60})")
        .expect("valid bare number/date regex")
});

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::LayoutBlock;

    fn block(index: usize, text: &str) -> LayoutBlock {
        LayoutBlock {
            bbox: [0, index as u32 * 10, 100, index as u32 * 10 + 10],
            label: "Text".to_string(),
            content: format!("<p>{text}</p>"),
            text: text.to_string(),
        }
    }

    const BLOCKS: &[(&str, &str)] = &[
        ("Text", "Универсальный передаточный документ"),
        ("Text", "Счет-фактура № Исправление №"),
        ("Text", "47 от 30 сентября 2026 г. (1) -- от -- (1а)"),
        ("Text", "Продавец:"),
        ("Text", "Адрес:"),
        ("Text", "ООО \"Ромашка\""),
        ("Text", "ИНН/КПП продавца"),
        ("Text", "123456, Город, улица 1 7701304585/771701001"),
        ("Text", "(2) Покупатель:"),
        ("Text", "Адрес:"),
        ("Text", "ООО \"ЛЕСРЕСУРС\""),
        ("Text", "(2б) ИНН/КПП покупателя:"),
        ("Text", "664022, Город, улица 2"),
        ("Text", "(3) Валюта: наименование, код"),
        ("Text", "Рубли, 643"),
        ("Text", "Основание передачи (сдачи) / получения (приемки)"),
        ("Text", "Счет №9 от 30.09.2026"),
        (
            "Text",
            "Дата отгрузки, передачи (сдачи) « 30 » сентября 2026 года",
        ),
        ("Text", "Дата получения (приемки) « 30 » 09 2026 года"),
        (
            "Text",
            "Наименование экономического субъекта – составителя документа",
        ),
        ("Text", "ООО \"Ромашка\", ИНН/КПП/7701304585/771701001"),
        ("Text", "ООО ЛЕСРЕСУРС, ИНН/КПП/3808156861/381101001"),
    ];

    fn sample_blocks() -> Vec<LayoutBlock> {
        BLOCKS
            .iter()
            .enumerate()
            .map(|(index, (_, text))| block(index, text))
            .collect()
    }

    #[test]
    fn extracts_requisites_from_separate_label_blocks() {
        let fields = extract_fields(&sample_blocks());
        assert_eq!(
            fields[&FieldKind::SellerName].value,
            "ООО \"Ромашка\"",
            "{fields:?}"
        );
        assert_eq!(fields[&FieldKind::SellerInn].value, "7701304585");
        assert_eq!(fields[&FieldKind::SellerKpp].value, "771701001");
        assert_eq!(fields[&FieldKind::BuyerName].value, "ООО \"ЛЕСРЕСУРС\"");
        assert_eq!(fields[&FieldKind::SellerInn].valid, Some(true));
        assert_eq!(fields[&FieldKind::BuyerInn].valid, Some(true));
        assert_eq!(fields[&FieldKind::InvoiceNumber].value, "47");
        assert_eq!(fields[&FieldKind::InvoiceDate].value, "30.09.2026");
        assert_eq!(fields[&FieldKind::BasisNumber].value, "9");
        assert_eq!(fields[&FieldKind::BasisDate].value, "30.09.2026");
        assert_eq!(fields[&FieldKind::Currency].value, "RUB");
        assert_eq!(fields[&FieldKind::ShipmentDate].value, "30.09.2026");
        assert_eq!(fields[&FieldKind::ReceiptDate].value, "30.09.2026");
    }

    #[test]
    fn buyer_tax_id_falls_back_to_the_composed_entity_block() {
        let mut blocks = sample_blocks();
        blocks.retain(|block| !block.text.contains("3808156861"));
        blocks.push(block(30, "ООО ЛЕСРЕСУРС, ИНН/КПП/3808156861/381101001"));
        let fields = extract_fields(&blocks);
        assert_eq!(fields[&FieldKind::BuyerInn].value, "3808156861");
        assert_eq!(fields[&FieldKind::BuyerKpp].value, "381101001");
    }

    #[test]
    fn individual_entrepreneur_has_a_standalone_twelve_digit_inn() {
        let blocks = vec![
            block(0, "Продавец Москвалев Антон Андреевич"),
            block(1, "ИНН/КПП 381806162946"),
            block(2, "Покупатель ООО \"Лесресурс\""),
            block(3, "ИНН/КПП 3808156861 / 380843001"),
        ];
        let fields = extract_fields(&blocks);
        assert_eq!(
            fields[&FieldKind::SellerName].value,
            "Москвалев Антон Андреевич"
        );
        assert_eq!(fields[&FieldKind::SellerInn].value, "381806162946");
        assert_eq!(fields[&FieldKind::SellerInn].valid, Some(true));
        assert!(!fields.contains_key(&FieldKind::SellerKpp));
        assert_eq!(fields[&FieldKind::BuyerInn].value, "3808156861");
        assert_eq!(fields[&FieldKind::BuyerKpp].value, "380843001");
    }

    #[test]
    fn invalid_inn_is_kept_but_marked_invalid() {
        let blocks = vec![
            block(0, "Продавец: ООО \"Ромашка\""),
            block(1, "ИНН/КПП продавца 7701304586/771701001"),
        ];
        let fields = extract_fields(&blocks);
        assert_eq!(fields[&FieldKind::SellerInn].value, "7701304586");
        assert_eq!(fields[&FieldKind::SellerInn].valid, Some(false));
    }

    #[test]
    fn currency_can_appear_far_down_the_header() {
        let mut blocks: Vec<LayoutBlock> = (0..30)
            .map(|index| block(index, &format!("строка {index}")))
            .collect();
        blocks.push(block(30, "(3) Валюта: наименование, код"));
        blocks.push(block(31, "Рубли, 643"));
        let fields = extract_fields(&blocks);
        assert_eq!(fields[&FieldKind::Currency].value, "RUB");
    }

    #[test]
    fn bare_legal_form_is_skipped_but_reversed_order_is_kept() {
        assert_eq!(legal_entity("ООО"), None);
        assert_eq!(
            legal_entity("Лесресурс ООО").as_deref(),
            Some("Лесресурс ООО")
        );
        assert_eq!(
            legal_entity("ООО \"Ромашка\", ИНН 123").as_deref(),
            Some("ООО \"Ромашка\"")
        );
    }

    #[test]
    fn quote_styles_are_normalized_for_comparison() {
        assert_eq!(
            normalize_name("ООО «Ромашка»"),
            normalize_name("ООО \"РОМАШКА\"")
        );
    }

    #[test]
    fn number_normalization_removes_spaces_and_hash() {
        assert_eq!(normalize_doc_number(" № 47 "), "47");
        assert_eq!(normalize_doc_number("00-000 091"), "00-000091");
    }
}
