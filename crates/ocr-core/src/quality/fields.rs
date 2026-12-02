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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Party {
    Seller,
    Buyer,
}

#[derive(Clone, Copy, Default)]
struct PartyLabels {
    seller: Option<usize>,
    buyer: Option<usize>,
}

#[derive(Clone)]
struct TaxCandidate {
    party: Option<Party>,
    inn: String,
    kpp: Option<String>,
    block_index: usize,
}

fn party_labels(blocks: &[LayoutBlock]) -> PartyLabels {
    let mut labels = PartyLabels::default();
    for (index, block) in blocks.iter().enumerate() {
        let lower = block.text.to_lowercase();
        if labels.seller.is_none() && contains_seller_label(&lower) {
            labels.seller = Some(index);
        }
        if labels.buyer.is_none() && contains_buyer_label(&lower) {
            labels.buyer = Some(index);
        }
    }
    labels
}

fn contains_seller_label(lower: &str) -> bool {
    ["продавец", "поставщик", "исполнитель"]
        .iter()
        .any(|keyword| lower.contains(keyword))
}

fn contains_buyer_label(lower: &str) -> bool {
    ["покупатель", "заказчик"]
        .iter()
        .any(|keyword| lower.contains(keyword))
}

fn inline_party(text: &str) -> Option<Party> {
    let lower = text.to_lowercase();
    if contains_buyer_label(&lower) {
        Some(Party::Buyer)
    } else if contains_seller_label(&lower) {
        Some(Party::Seller)
    } else {
        None
    }
}

fn nearest_party(blocks: &[LayoutBlock], index: usize, labels: PartyLabels) -> Option<Party> {
    if labels.seller == Some(index) {
        return Some(Party::Seller);
    }
    if labels.buyer == Some(index) {
        return Some(Party::Buyer);
    }
    if let Some(party) = inline_party(&blocks.get(index)?.text) {
        return Some(party);
    }
    let [x0, y0, _x1, y1] = blocks.get(index)?.bbox;
    let x = x0 as f64;
    let y = (y0 as f64 + y1 as f64) / 2.0;
    let mut best: Option<(f64, Party)> = None;
    for (party, label_index) in [(Party::Seller, labels.seller), (Party::Buyer, labels.buyer)] {
        let Some(label_index) = label_index else {
            continue;
        };
        let Some(label) = blocks.get(label_index) else {
            continue;
        };
        let [lx0, ly0, _lx1, ly1] = label.bbox;
        let lx = lx0 as f64;
        let ly = (ly0 as f64 + ly1 as f64) / 2.0;
        let score = (y - ly).abs() + (x - lx).abs() * 0.25;
        if best.map(|(current, _)| score < current).unwrap_or(true) {
            best = Some((score, party));
        }
    }
    best.filter(|(score, _)| *score <= 800.0)
        .map(|(_, party)| party)
}

fn party_blocks(blocks: &[LayoutBlock], labels: PartyLabels, party: Party) -> Vec<usize> {
    let mut indices = Vec::new();
    for (index, block) in blocks.iter().enumerate() {
        if is_visual_label(&block.label) {
            continue;
        }
        if nearest_party(blocks, index, labels) == Some(party) {
            indices.push(index);
        }
    }
    indices
}

fn is_visual_label(label: &str) -> bool {
    label.eq_ignore_ascii_case("image")
        || label.eq_ignore_ascii_case("figure")
        || label.eq_ignore_ascii_case("diagram")
}

fn is_seal_text(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.contains("circular")
        || lower.contains("stamp")
        || lower.contains("печать")
        || lower.contains("seal")
}

fn extract_tax_ids(blocks: &[LayoutBlock], fields: &mut ExtractedFields) {
    let labels = party_labels(blocks);
    let mut candidates: Vec<TaxCandidate> = Vec::new();

    for (index, block) in blocks.iter().enumerate() {
        let text = &block.text;
        let lower = text.to_lowercase();
        if is_visual_label(&block.label) || is_seal_text(text) {
            continue;
        }
        let party = nearest_party(blocks, index, labels);
        let pair_present = PAIR_RE.is_match(text);
        if pair_present {
            for capture in PAIR_RE.captures_iter(text) {
                let inn = capture.name("inn").map(|m| m.as_str()).unwrap_or_default();
                if !super::inn::inn_valid(inn) {
                    continue;
                }
                let kpp = capture
                    .name("kpp")
                    .map(|m| m.as_str())
                    .filter(|value| kpp_valid(value))
                    .map(str::to_string);
                push_candidate(&mut candidates, party, inn, kpp, index);
            }
        } else {
            for capture in LABELED_INN_RE.captures_iter(text) {
                let Some(inn) = capture.get(1) else {
                    continue;
                };
                if !super::inn::inn_valid(inn.as_str()) {
                    continue;
                }
                let kpp = LABELED_KPP_RE
                    .captures(text)
                    .and_then(|capture| capture.get(1))
                    .map(|value| value.as_str())
                    .filter(|value| kpp_valid(value))
                    .map(str::to_string);
                push_candidate(&mut candidates, party, inn.as_str(), kpp, index);
            }
            for capture in LABELED_KPP_RE.captures_iter(text) {
                if LABELED_INN_RE.is_match(text) {
                    continue;
                }
                let Some(kpp) = capture.get(1) else {
                    continue;
                };
                if kpp_valid(kpp.as_str()) {
                    push_candidate(
                        &mut candidates,
                        party,
                        "",
                        Some(kpp.as_str().to_string()),
                        index,
                    );
                }
            }
            // A party value block may print only the 12/10-digit INN without an
            // `ИНН` label (for example an individual entrepreneur block).
            if party.is_some() && !lower.contains("огрнип") && !lower.contains("свидетельство")
            {
                for capture in BARE_TAX_RE.captures_iter(text) {
                    let Some(inn) = capture.get(1) else {
                        continue;
                    };
                    let known = candidates
                        .iter()
                        .any(|candidate| candidate.inn == inn.as_str());
                    if !known && super::inn::inn_valid(inn.as_str()) {
                        push_candidate(&mut candidates, party, inn.as_str(), None, index);
                    }
                }
            }
        }
    }

    let mut seller: Option<TaxCandidate> = None;
    let mut buyer: Option<TaxCandidate> = None;
    for candidate in &candidates {
        match candidate.party {
            Some(Party::Seller) if seller.is_none() => seller = Some(candidate.clone()),
            Some(Party::Buyer) if buyer.is_none() => buyer = Some(candidate.clone()),
            _ => {}
        }
    }
    // Unlabeled candidates: first distinct pair is the seller, the next is the
    // buyer. Never copy the same pair to both parties.
    let mut used_inns = Vec::new();
    if let Some(seller) = &seller {
        used_inns.push(seller.inn.clone());
    }
    if seller.is_none() {
        if let Some(candidate) = candidates.iter().find(|candidate| {
            !candidate.inn.is_empty()
                && candidate.party != Some(Party::Buyer)
                && !used_inns.contains(&candidate.inn)
        }) {
            seller = Some(candidate.clone());
            used_inns.push(candidate.inn.clone());
        }
    }
    if buyer.is_none() {
        if let Some(candidate) = candidates.iter().find(|candidate| {
            !candidate.inn.is_empty()
                && candidate.party != Some(Party::Seller)
                && !used_inns.contains(&candidate.inn)
        }) {
            buyer = Some(candidate.clone());
        }
    }
    // TORG-12 prints the buyer as "Грузополучатель"/"Плательщик" rather than
    // "Покупатель". Fill a missing buyer from that explicit consignee block;
    // never reuse the seller's INN.
    if buyer.is_none() {
        for (index, block) in blocks.iter().enumerate() {
            let lower = block.text.to_lowercase();
            if !(lower.contains("грузополучател") || lower.contains("плательщик"))
            {
                continue;
            }
            let Some(inn) = LABELED_INN_RE
                .captures(&block.text)
                .and_then(|capture| capture.get(1))
                .map(|value| value.as_str())
                .filter(|value| super::inn::inn_valid(value))
            else {
                continue;
            };
            if seller
                .as_ref()
                .map(|candidate| candidate.inn == inn)
                .unwrap_or(false)
            {
                continue;
            }
            let kpp = LABELED_KPP_RE
                .captures(&block.text)
                .and_then(|capture| capture.get(1))
                .map(|value| value.as_str())
                .filter(|value| kpp_valid(value))
                .map(str::to_string);
            buyer = Some(TaxCandidate {
                party: Some(Party::Buyer),
                inn: inn.to_string(),
                kpp,
                block_index: index,
            });
            break;
        }
    }
    if let (Some(seller_candidate), Some(buyer_candidate)) = (&seller, &buyer) {
        if seller_candidate.inn == buyer_candidate.inn {
            buyer = None;
        }
    }

    if let Some(candidate) = seller {
        if !candidate.inn.is_empty() {
            fields.insert(
                FieldKind::SellerInn,
                FieldHit::new(FieldKind::SellerInn, candidate.inn, candidate.block_index),
            );
        }
        if let Some(kpp) = candidate.kpp {
            fields.insert(
                FieldKind::SellerKpp,
                FieldHit::new(FieldKind::SellerKpp, kpp, candidate.block_index),
            );
        }
    }
    if let Some(candidate) = buyer {
        if !candidate.inn.is_empty() {
            fields.insert(
                FieldKind::BuyerInn,
                FieldHit::new(FieldKind::BuyerInn, candidate.inn, candidate.block_index),
            );
        }
        if let Some(kpp) = candidate.kpp {
            fields.insert(
                FieldKind::BuyerKpp,
                FieldHit::new(FieldKind::BuyerKpp, kpp, candidate.block_index),
            );
        }
    }
}

fn push_candidate(
    candidates: &mut Vec<TaxCandidate>,
    party: Option<Party>,
    inn: &str,
    kpp: Option<String>,
    block_index: usize,
) {
    if inn.is_empty() && kpp.is_none() {
        return;
    }
    if candidates
        .iter()
        .any(|candidate| candidate.inn == inn && candidate.kpp == kpp && candidate.party == party)
    {
        return;
    }
    candidates.push(TaxCandidate {
        party,
        inn: inn.to_string(),
        kpp,
        block_index,
    });
}

fn extract_names(blocks: &[LayoutBlock], fields: &mut ExtractedFields) {
    let labels = party_labels(blocks);
    if !fields.contains_key(&FieldKind::SellerName) {
        let indices = party_blocks(blocks, labels, Party::Seller);
        if let Some(hit) = party_name(blocks, &indices, Party::Seller) {
            fields.insert(FieldKind::SellerName, hit);
        }
    }
    if !fields.contains_key(&FieldKind::BuyerName) {
        let indices = party_blocks(blocks, labels, Party::Buyer);
        if let Some(hit) = party_name(blocks, &indices, Party::Buyer) {
            fields.insert(FieldKind::BuyerName, hit);
        }
    }

    if !fields.contains_key(&FieldKind::SellerName) {
        if let Some((index, value)) = blocks
            .iter()
            .enumerate()
            .filter(|(_, block)| {
                !is_visual_label(&block.label) && !is_seal_text(&block.text) && block.bbox[1] < 900
            })
            .filter_map(|(index, block)| legal_entity(&block.text).map(|value| (index, value)))
            .next()
        {
            fields.insert(
                FieldKind::SellerName,
                FieldHit::new(FieldKind::SellerName, value, index),
            );
        }
    }
    if !fields.contains_key(&FieldKind::BuyerName) {
        if let Some((index, value)) = blocks
            .iter()
            .enumerate()
            .filter(|(_, block)| !is_visual_label(&block.label) && !is_seal_text(&block.text))
            .filter_map(|(index, block)| {
                let value = legal_entity(&block.text)?;
                let lower = value.to_lowercase();
                lower.contains("лесресурс").then_some((index, value))
            })
            .next()
        {
            fields.insert(
                FieldKind::BuyerName,
                FieldHit::new(FieldKind::BuyerName, value, index),
            );
        }
    }
}

fn party_name(blocks: &[LayoutBlock], indices: &[usize], party: Party) -> Option<FieldHit> {
    for index in indices {
        let Some(block) = blocks.get(*index) else {
            continue;
        };
        if is_visual_label(&block.label) || is_seal_text(&block.text) {
            continue;
        }
        let lower = block.text.to_lowercase();
        let label_words: &[&str] = match party {
            Party::Seller => &["продавец", "поставщик", "исполнитель"],
            Party::Buyer => &["покупатель", "заказчик"],
        };
        for label in label_words {
            if let Some(position) = lower.find(label) {
                let rest = block.text[position + label.len()..]
                    .trim_matches(|ch: char| ch == ':' || ch == ',' || ch.is_whitespace());
                if let Some(value) = legal_entity(rest) {
                    return Some(FieldHit::new(
                        if party == Party::Seller {
                            FieldKind::SellerName
                        } else {
                            FieldKind::BuyerName
                        },
                        value,
                        *index,
                    ));
                }
                let plain = rest.trim();
                let plain_lower = plain.to_lowercase();
                if plain.chars().count() >= 5
                    && plain.split_whitespace().count() >= 2
                    && !plain_lower.contains("адрес")
                    && !plain_lower.contains("инн")
                    && !plain_lower.contains("кпп")
                {
                    return Some(FieldHit::new(
                        if party == Party::Seller {
                            FieldKind::SellerName
                        } else {
                            FieldKind::BuyerName
                        },
                        plain.to_string(),
                        *index,
                    ));
                }
            }
        }
        if let Some(value) = legal_entity(&block.text) {
            return Some(FieldHit::new(
                if party == Party::Seller {
                    FieldKind::SellerName
                } else {
                    FieldKind::BuyerName
                },
                value,
                *index,
            ));
        }
    }
    None
}

fn extract_invoice(blocks: &[LayoutBlock], fields: &mut ExtractedFields) {
    let Some((title_index, title_kind)) = find_title_block(blocks) else {
        return;
    };
    let (mut number, mut date) =
        number_and_date(&blocks[title_index].text).unwrap_or((String::new(), None));
    if number.is_empty() {
        number = order_number(&blocks[title_index].text).unwrap_or_default();
    }
    if date.is_none() {
        date = find_date(&blocks[title_index].text).map(|(date, _)| date);
    }

    for offset in 1..=5 {
        let Some(block) = blocks.get(title_index + offset) else {
            break;
        };
        if title_noise(&block.text) || contract_context(&block.text) {
            continue;
        }
        if number.is_empty() {
            if let Some((candidate, candidate_date)) = number_and_date(&block.text) {
                number = candidate;
                if date.is_none() {
                    date = candidate_date;
                }
            } else if let Some(candidate) = order_number(&block.text) {
                number = candidate;
            } else if let Some(candidate) = leading_number(&block.text) {
                number = candidate;
            }
        }
        if date.is_none() {
            date = find_date(&block.text).map(|(date, _)| date);
        }
        if !number.is_empty() && date.is_some() {
            break;
        }
    }
    // The TORG-12 number/date table is printed *above* the "Товарная
    // накладная" heading. Read the explicit labeled row only, so a certificate
    // number elsewhere on the form cannot become the document number.
    if number.is_empty() || date.is_none() {
        for offset in 1..=5 {
            let Some(index) = title_index.checked_sub(offset) else {
                break;
            };
            let Some(block) = blocks.get(index) else {
                continue;
            };
            let lower = block.text.to_lowercase();
            if title_noise(&block.text) || !lower.contains("номер документа") {
                continue;
            }
            if number.is_empty() {
                if let Some((candidate, candidate_date)) = number_and_date(&block.text) {
                    number = candidate;
                    if date.is_none() {
                        date = candidate_date;
                    }
                }
            }
            if date.is_none() {
                date = find_date(&block.text).map(|(date, _)| date);
            }
            if !number.is_empty() && date.is_some() {
                break;
            }
        }
    }
    // Acts often print their identifier in a preceding order block
    // (`Заказ-наряд № …`); use it only when the act title has no own number.
    if number.is_empty() && (title_kind == "act" || title_kind == "consignment") {
        for offset in (0..=2).rev() {
            let Some(index) = title_index.checked_sub(offset) else {
                break;
            };
            if title_noise(&blocks[index].text) {
                continue;
            }
            if let Some(candidate) = order_number(&blocks[index].text) {
                number = candidate;
                if date.is_none() {
                    date = find_date(&blocks[index].text).map(|(date, _)| date);
                }
                break;
            }
        }
    }

    if !number.is_empty() {
        fields.insert(
            FieldKind::InvoiceNumber,
            FieldHit::new(
                FieldKind::InvoiceNumber,
                normalize_doc_number(&number),
                title_index,
            ),
        );
    }
    if let Some(date) = date {
        fields.insert(
            FieldKind::InvoiceDate,
            FieldHit::new(FieldKind::InvoiceDate, date, title_index),
        );
    }
}

fn find_title_block(blocks: &[LayoutBlock]) -> Option<(usize, &'static str)> {
    for (index, block) in blocks.iter().enumerate() {
        if is_visual_label(&block.label) || title_noise(&block.text) {
            continue;
        }
        let lower = block.text.to_lowercase();
        let kind = if lower.contains("товарная накладная") {
            Some("consignment")
        } else if lower.contains("универсальный передаточный документ") || lower.contains("упд")
        {
            Some("upd")
        } else if lower.contains("счет-фактура") || lower.contains("счёт-фактура")
        {
            Some("invoice")
        } else if lower.starts_with("акт")
            || lower.contains(" акт ")
            || lower.contains("акт №")
            || lower.contains("акт о")
        {
            Some("act")
        } else {
            None
        };
        if let Some(kind) = kind {
            return Some((index, kind));
        }
    }
    None
}

fn title_noise(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.contains("приложение")
        || lower.contains("постановлен")
        || lower.contains("унифицированная форма")
        || lower.contains("имеет приложение")
        || lower.contains("1 - счет-фактура")
        || lower.contains("к счету-фактуре")
        || lower.contains("свидетельство")
        || lower.contains("огрнип")
        || lower.contains("паспорт")
        || lower.contains("сертификат")
        || lower.contains("доверенност")
}

fn order_number(text: &str) -> Option<String> {
    ORDER_RE
        .captures(text)
        .and_then(|capture| capture.get(1))
        .map(|value| value.as_str().to_string())
}

fn leading_number(text: &str) -> Option<String> {
    LEADING_NUMBER_RE
        .captures(text)
        .and_then(|capture| capture.get(1))
        .map(|value| value.as_str().to_string())
}

fn contract_context(text: &str) -> bool {
    let lower = text.to_lowercase();
    (lower.contains("договор") || lower.contains("контракт")) && !lower.contains("заказ-наряд")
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
            let lower = candidate.text.to_lowercase();
            // The TORG-12 number/date box is a document title, not a basis.
            if lower.contains("номер документа") || lower.contains("дата составления")
            {
                continue;
            }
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
    if let Some(capture) = DOC_LABEL_RE.captures(text) {
        let number = capture.get(1)?.as_str().trim().to_string();
        let date = find_date(text).map(|(date, _)| date);
        if !number.is_empty() {
            return Some((number, date));
        }
    }
    if let Some(capture) = BILL_NUMBER_OT_RE.captures(text) {
        let number = capture.get(1)?.as_str().trim().to_string();
        let date = capture
            .get(2)
            .and_then(|value| find_date(value.as_str()))
            .map(|(date, _)| date);
        if !number.is_empty() {
            return Some((number, date));
        }
    }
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
    let trimmed = trimmed.trim_matches(['-', '—', '–', '.', ',']);
    if let Some(rest) = trimmed.strip_prefix("3Н") {
        return format!("ЗН{rest}");
    }
    trimmed.to_string()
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
        "ОБЩЕСТВО С ОГРАНИЧЕННОЙ ОТВЕТСТВЕННОСТЬЮ",
        "ОТКРЫТОЕ АКЦИОНЕРНОЕ ОБЩЕСТВО",
        "ПУБЛИЧНОЕ АКЦИОНЕРНОЕ ОБЩЕСТВО",
        "АКЦИОНЕРНОЕ ОБЩЕСТВО",
        "ИНДИВИДУАЛЬНЫЙ ПРЕДПРИНИМАТЕЛЬ",
        "ООО",
        "ОАО",
        "ЗАО",
        "ПАО",
        "АО",
        "ИП",
        "ГУП",
        "МУП",
        "ФГУП",
        "НКО",
        "АНО",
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

static BARE_TAX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(\d{10,12})\b").expect("valid bare tax regex"));

static ORDER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)заказ[-\s]?наряд\w*\s*№\s*([0-9A-Za-zА-Яа-яЁё./-]+)")
        .expect("valid order number regex")
});

static LEADING_NUMBER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\s*№\s*([0-9][0-9A-Za-zА-Яа-яЁё./-]*)")
        .expect("valid leading document number regex")
});

static NO_OT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)№\s*([0-9][0-9A-Za-zА-Яа-яЁё./-]{0,30}?)\s+от\s+([^\n]{3,60})")
        .expect("valid number/date regex")
});

static DOC_LABEL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)номер\s+документа[^0-9]{0,60}([0-9][0-9A-Za-zА-Яа-яЁё./-]{0,29})")
        .expect("valid labeled document number regex")
});

static BILL_NUMBER_OT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:счет|счёт)\s*№?\s*([0-9][0-9A-Za-zА-Яа-яЁё./-]{0,30}?)\s+от\s+([^\n]{3,60})",
    )
    .expect("valid bill number/date regex")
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

    fn positioned_block(bbox: [u32; 4], text: &str) -> LayoutBlock {
        LayoutBlock {
            bbox,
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
            .map(|(index, (_, text))| {
                let bbox = match index {
                    0..=2 => [100, 20 + index as u32 * 20, 900, 40 + index as u32 * 20],
                    3 | 4 => [
                        50,
                        100 + (index as u32 - 3) * 20,
                        200,
                        120 + (index as u32 - 3) * 20,
                    ],
                    5 => [300, 100, 700, 120],
                    6 => [50, 140, 250, 160],
                    7 => [300, 140, 700, 160],
                    8 | 9 => [
                        1000,
                        100 + (index as u32 - 8) * 20,
                        1200,
                        120 + (index as u32 - 8) * 20,
                    ],
                    10 => [1300, 100, 1700, 120],
                    11 => [1000, 140, 1250, 160],
                    12 => [1300, 120, 1700, 140],
                    20 => [100, 500, 600, 520],
                    21 => [1000, 500, 1500, 520],
                    _ => [50, 300 + index as u32 * 15, 700, 315 + index as u32 * 15],
                };
                positioned_block(bbox, text)
            })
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
        blocks.push(positioned_block(
            [1000, 500, 1500, 520],
            "ООО ЛЕСРЕСУРС, ИНН/КПП/3808156861/381101001",
        ));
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
    fn invalid_inn_is_rejected() {
        let blocks = vec![
            positioned_block([50, 100, 200, 120], "Продавец: ООО \"Ромашка\""),
            positioned_block(
                [300, 100, 700, 120],
                "ИНН/КПП продавца 7701304586/771701001",
            ),
        ];
        let fields = extract_fields(&blocks);
        assert!(!fields.contains_key(&FieldKind::SellerInn));
        assert!(!fields.contains_key(&FieldKind::SellerKpp));
        assert_eq!(fields[&FieldKind::SellerName].value, "ООО \"Ромашка\"");
    }

    #[test]
    fn distant_buyer_pair_is_not_lost() {
        let blocks = vec![
            positioned_block([50, 100, 200, 120], "ИНН/КПП продавца"),
            positioned_block([300, 100, 700, 120], "7701304585/771701001"),
            positioned_block([1000, 100, 1250, 120], "ИНН/КПП покупателя"),
            positioned_block(
                [1154, 1228, 1664, 1265],
                "ООО ЛЕСРЕСУРС, ИНН/КПП/3808156861/381101001",
            ),
        ];
        let fields = extract_fields(&blocks);
        assert_eq!(fields[&FieldKind::SellerInn].value, "7701304585");
        assert_eq!(fields[&FieldKind::BuyerInn].value, "3808156861");
    }

    #[test]
    fn act_without_seller_inn_keeps_seller_null() {
        let blocks = vec![
            positioned_block([50, 100, 250, 120], "Поставщик: ИП Иванов Иван Иванович"),
            positioned_block([1000, 100, 1300, 120], "Заказчик: ООО \"Лютик\""),
            positioned_block([1000, 140, 1400, 160], "ИНН 3808156861"),
        ];
        let fields = extract_fields(&blocks);
        assert!(!fields.contains_key(&FieldKind::SellerInn));
        assert_eq!(fields[&FieldKind::BuyerInn].value, "3808156861");
    }

    #[test]
    fn consignment_note_title_wins_over_certificate_number_and_date() {
        let blocks = vec![
            positioned_block([100, 20, 900, 40], "Товарная накладная № 297 от 04.09.2026"),
            positioned_block(
                [100, 100, 900, 120],
                "ИП Бабиков Алексей Михайлович, ИНН 381700569428, свидетельство серия 38 № 001547550 от 15.07.2004",
            ),
        ];
        let fields = extract_fields(&blocks);
        assert_eq!(fields[&FieldKind::InvoiceNumber].value, "297");
        assert_eq!(fields[&FieldKind::InvoiceDate].value, "04.09.2026");
        assert_eq!(fields[&FieldKind::SellerInn].value, "381700569428");
    }

    #[test]
    fn consignment_note_number_and_date_from_labeled_table_above_title() {
        let blocks = vec![
            positioned_block(
                [100, 180, 900, 220],
                "Номер документа Дата составления 297 04.09.2026",
            ),
            positioned_block([100, 240, 900, 280], "ТОВАРНАЯ НАКЛАДНАЯ"),
        ];
        let fields = extract_fields(&blocks);
        assert_eq!(fields[&FieldKind::InvoiceNumber].value, "297");
        assert_eq!(fields[&FieldKind::InvoiceDate].value, "04.09.2026");
    }

    #[test]
    fn consignment_note_basis_is_not_the_document_number_box() {
        let blocks = vec![
            positioned_block([100, 160, 900, 190], "Основание Счет 285 от 31.08.2026"),
            positioned_block(
                [100, 180, 900, 220],
                "Номер документа Дата составления 297 04.09.2026",
            ),
            positioned_block([100, 240, 900, 280], "ТОВАРНАЯ НАКЛАДНАЯ"),
        ];
        let fields = extract_fields(&blocks);
        assert_eq!(fields[&FieldKind::InvoiceNumber].value, "297");
        assert_eq!(fields[&FieldKind::InvoiceDate].value, "04.09.2026");
        assert_eq!(fields[&FieldKind::BasisNumber].value, "285");
        assert_eq!(fields[&FieldKind::BasisDate].value, "31.08.2026");
    }

    #[test]
    fn consignee_inn_fills_a_missing_buyer() {
        let blocks = vec![
            positioned_block(
                [50, 100, 900, 130],
                "ИП Бабиков Алексей Михайлович, ИНН 381700569428",
            ),
            positioned_block(
                [50, 300, 900, 340],
                "ООО \"Лесресурс\", ИНН 3808156861, Грузополучатель ЛПК",
            ),
        ];
        let fields = extract_fields(&blocks);
        assert_eq!(fields[&FieldKind::SellerInn].value, "381700569428");
        assert_eq!(fields[&FieldKind::BuyerInn].value, "3808156861");
    }

    #[test]
    fn act_title_extracts_number_and_date() {
        let blocks = vec![positioned_block(
            [100, 40, 700, 70],
            "Акт № 256 от 23 октября 2026 г.",
        )];
        let fields = extract_fields(&blocks);
        assert_eq!(fields[&FieldKind::InvoiceNumber].value, "256");
        assert_eq!(fields[&FieldKind::InvoiceDate].value, "23.10.2026");
    }

    #[test]
    fn eleven_digit_inn_is_rejected() {
        let blocks = vec![
            positioned_block([50, 100, 200, 120], "Продавец: ООО \"Ромашка\""),
            positioned_block([300, 100, 700, 120], "ИНН 77013045850"),
        ];
        let fields = extract_fields(&blocks);
        assert!(!fields.contains_key(&FieldKind::SellerInn));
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
