//! Russian money, quantity and percentage parsing.
//!
//! The parsers are deliberately conservative: anything that is not an
//! unambiguous number (`—`, `X`, `без акциза`, an empty cell) returns `None`
//! instead of a guess. Money is normalized to integer kopecks so arithmetic is
//! exact and `601 505.00` / `601 505,00` compare equal.

/// Parse a monetary amount into kopecks.
///
/// Accepted forms: `601 505.00`, `601 505,00`, `1.234.567,89`, `1234.56`,
/// `1 234`, `-12.30`, `(12.30)`. A lone dot is always the decimal separator for
/// money; a lone comma is the decimal separator too.
pub fn parse_money_kopecks(raw: &str) -> Option<i64> {
    let cleaned = clean_number(raw, true)?;
    if cleaned.is_empty() {
        return None;
    }
    parse_decimal(&cleaned, 2).map(|value| value as i64)
}

/// Parse a price with up to four decimal places into ten-thousandths of a
/// ruble. Invoice unit prices are often printed with 4 decimals while the line
/// total is rounded to kopecks.
pub fn parse_price_ten_thousandths(raw: &str) -> Option<i64> {
    let cleaned = clean_number(raw, true)?;
    if cleaned.is_empty() {
        return None;
    }
    parse_decimal(&cleaned, 4).map(|value| value as i64)
}

/// Parse a quantity with up to four decimal places into ten-thousandths.
pub fn parse_quantity_ten_thousandths(raw: &str) -> Option<i64> {
    let cleaned = clean_number(raw, false)?;
    if cleaned.is_empty() {
        return None;
    }
    parse_decimal(&cleaned, 4).map(|value| value as i64)
}

/// True when the printed value has more than two digits after its decimal
/// separator (a 4-decimal unit price, not a money total).
pub fn has_more_than_two_decimals(raw: &str) -> bool {
    let trimmed = raw.trim();
    let Some(index) = trimmed.rfind([',', '.']) else {
        return false;
    };
    trimmed[index + 1..]
        .chars()
        .filter(|ch| ch.is_ascii_digit())
        .count()
        > 2
}

/// Parse a quantity into thousandths (`1,000` → `1000`, `2.5` → `2500`).
///
/// Russian documents use a comma as the decimal separator. A dot is treated as
/// a decimal separator; when exactly three digits follow it the value is also
/// ambiguous with a thousands separator, which [`quantity_variants`] exposes.
pub fn parse_quantity_milli(raw: &str) -> Option<Quantity> {
    let cleaned = clean_number(raw, false)?;
    if cleaned.is_empty() {
        return None;
    }
    let (integer, fraction, dot_ambiguous) = split_decimal(&cleaned, false)?;
    let mut milli = integer.checked_mul(1000)?;
    milli = milli.checked_add(fraction_to_scale(&fraction, 3)?)?;
    Some(Quantity {
        milli,
        ambiguous: dot_ambiguous,
    })
}

/// All plausible quantity values for a cell, primary first.
///
/// `1.000` yields `[1000, 1_000_000]`: decimal one, or one thousand. The
/// arithmetic solver tries both and the report keeps the chosen interpretation.
pub fn quantity_variants(raw: &str) -> Vec<i64> {
    let Some(primary) = parse_quantity_milli(raw) else {
        return Vec::new();
    };
    let mut out = vec![primary.milli];
    if primary.ambiguous {
        if let Some(thousands) = parse_dot_as_thousands(raw) {
            if !out.contains(&thousands) {
                out.push(thousands);
            }
        }
    }
    out
}

/// Parse a percentage such as `5%`, `5`, `20 %` into hundredths of a percent
/// (`5` → `500`). `без акциза` and `X` return `None`.
pub fn parse_rate_hundredths(raw: &str) -> Option<i64> {
    let value = raw.trim();
    if value.is_empty() {
        return None;
    }
    let without_percent = value.trim_end_matches('%').trim_end();
    let cleaned = clean_number(without_percent, false)?;
    if cleaned.is_empty() {
        return None;
    }
    parse_decimal(&cleaned, 2).map(|value| value as i64)
}

/// A parsed quantity with a marker for the `1.000` ambiguity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quantity {
    pub milli: i64,
    pub ambiguous: bool,
}

/// Format kopecks the way a Russian invoice prints them: `601 505.00`.
pub fn format_money(kopecks: i64) -> String {
    let negative = kopecks < 0;
    let absolute = kopecks.unsigned_abs();
    let units = absolute / 100;
    let cents = absolute % 100;
    let mut digits = units.to_string();
    let mut grouped = String::new();
    while digits.len() > 3 {
        let split = digits.len() - 3;
        grouped.insert_str(0, &format!("\u{a0}{}", &digits[split..]));
        digits.truncate(split);
    }
    grouped.insert_str(0, &digits);
    format!("{}{grouped}.{cents:02}", if negative { "-" } else { "" })
}

/// Format thousandths as a Russian quantity (`1000` → `1,000`).
pub fn format_quantity(milli: i64) -> String {
    let negative = milli < 0;
    let absolute = milli.unsigned_abs();
    let units = absolute / 1000;
    let fraction = absolute % 1000;
    let mut digits = units.to_string();
    let mut grouped = String::new();
    while digits.len() > 3 {
        let split = digits.len() - 3;
        grouped.insert_str(0, &format!("\u{a0}{}", &digits[split..]));
        digits.truncate(split);
    }
    grouped.insert_str(0, &digits);
    if fraction == 0 {
        format!("{}{grouped},000", if negative { "-" } else { "" })
    } else {
        format!("{}{grouped},{fraction:03}", if negative { "-" } else { "" })
    }
}

fn clean_number(raw: &str, money: bool) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "—" | "-" | "–" | "x" | "х" | "n/a" | "нет" | "без акциза"
    ) {
        return None;
    }
    let mut out = String::with_capacity(trimmed.len());
    let mut negative = false;
    for ch in trimmed.chars() {
        match ch {
            '0'..='9' => out.push(ch),
            ',' => out.push(','),
            '.' => out.push('.'),
            '-' | '−' => negative = true,
            '(' | ')' => negative = true,
            '\u{a0}' | '\u{202f}' | ' ' | '\t' | '\n' | '\r' => {}
            '₽' | 'р' | 'Р' | 'у' | 'б' | 'к' | 'о' | 'п' | 'R' | 'U' | 'B' => {}
            '%' if !money => {}
            _ => return None,
        }
    }
    if out.is_empty() {
        return None;
    }
    if negative {
        out.insert(0, '-');
    }
    Some(out)
}

/// Split a cleaned number into integer and fraction digits.
///
/// Returns `(integer_digits, fraction_digits, dot_ambiguous)`.
fn split_decimal(cleaned: &str, money: bool) -> Option<(i64, String, bool)> {
    let mut body = cleaned;
    let mut negative = false;
    if let Some(rest) = body.strip_prefix('-') {
        negative = true;
        body = rest;
    }
    if body.starts_with('-') || body.ends_with('-') {
        return None;
    }
    let comma = body.find(',');
    let dot = body.rfind('.');
    let had_dot = dot.is_some();
    let had_comma = comma.is_some();

    let normalized = match (comma, dot) {
        (Some(comma_index), Some(dot_index)) => {
            if comma_index > dot_index {
                // 1.234.567,89: dots are thousands, comma is decimal.
                let without_dots: String = body.chars().filter(|c| *c != '.').collect();
                without_dots.replacen(',', ".", 1)
            } else {
                // 1,234.56: commas are thousands, dot is decimal.
                let without_commas: String = body.chars().filter(|c| *c != ',').collect();
                without_commas
            }
        }
        (Some(_), None) => body.replacen(',', ".", 1),
        (None, Some(_)) => body.to_string(),
        (None, None) => body.to_string(),
    };

    let mut ambiguous = false;
    let normalized = normalized;
    if !money
        && had_dot
        && !had_comma
        && !normalized[..normalized.rfind('.').unwrap_or(0)].contains('.')
    {
        if let Some(dot_index) = normalized.find('.') {
            let fraction = &normalized[dot_index + 1..];
            if fraction.len() == 3 {
                ambiguous = true;
            }
        }
    }

    if !normalized.contains('.') {
        let integer = parse_integer(&normalized)?;
        return Some((integer, String::new(), ambiguous));
    }

    let mut parts = normalized.split('.');
    let integer_part = parts.next().unwrap_or_default();
    let fraction_part = parts.next().unwrap_or_default();
    if parts.next().is_some() {
        return None;
    }
    if integer_part.is_empty() || !integer_part.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    if !fraction_part.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let integer = parse_integer(integer_part)?;
    Some((
        if negative { -integer } else { integer },
        fraction_part.to_string(),
        ambiguous,
    ))
}

fn parse_decimal(cleaned: &str, scale: u32) -> Option<i128> {
    let (integer, fraction, _) = split_decimal(cleaned, true)?;
    let factor = 10i128.checked_pow(scale)?;
    let mut value = (integer as i128).checked_mul(factor)?;
    let digits = fraction_to_scale_i128(&fraction, scale)?;
    value = if integer < 0 {
        value.checked_sub(digits)?
    } else {
        value.checked_add(digits)?
    };
    Some(value)
}

fn parse_integer(digits: &str) -> Option<i64> {
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

fn fraction_to_scale(fraction: &str, scale: u32) -> Option<i64> {
    fraction_to_scale_i128(fraction, scale).map(|value| value as i64)
}

fn fraction_to_scale_i128(fraction: &str, scale: u32) -> Option<i128> {
    if fraction.is_empty() {
        return Some(0);
    }
    let wanted = scale as usize;
    if fraction.len() <= wanted {
        let mut padded = fraction.to_string();
        padded.extend(std::iter::repeat_n('0', wanted - fraction.len()));
        return padded.parse::<i128>().ok();
    }
    // Round half away from zero on the first dropped digit.
    let keep = fraction[..wanted].parse::<i128>().ok()?;
    let next = fraction.as_bytes()[wanted] as char;
    let round_up = next >= '5';
    Some(if round_up { keep + 1 } else { keep })
}

/// Re-parse `1.000` as thousands when the quantity cell is ambiguous.
fn parse_dot_as_thousands(raw: &str) -> Option<i64> {
    let cleaned = clean_number(raw, false)?;
    let body = cleaned.strip_prefix('-').unwrap_or(&cleaned);
    if body.matches('.').count() != 1 || body.contains(',') {
        return None;
    }
    let (integer, fraction) = body.split_once('.')?;
    if fraction.len() != 3 || integer.is_empty() {
        return None;
    }
    let integer = parse_integer(integer)?;
    let fraction = parse_integer(fraction)?;
    // `1.000` read as thousands is one thousand units: 1_000_000 thousandths.
    let units = integer.checked_mul(1000)?.checked_add(fraction)?;
    units.checked_mul(1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn money_accepts_russian_and_plain_formats() {
        assert_eq!(parse_money_kopecks("601 505.00"), Some(60_150_500));
        assert_eq!(parse_money_kopecks("601 505,00"), Some(60_150_500));
        assert_eq!(parse_money_kopecks("1.234.567,89"), Some(123_456_789));
        assert_eq!(parse_money_kopecks("1 234"), Some(123_400));
        assert_eq!(parse_money_kopecks("1234.56"), Some(123_456));
        assert_eq!(parse_money_kopecks("-12.30"), Some(-1_230));
        assert_eq!(parse_money_kopecks("(12.30)"), Some(-1_230));
        assert_eq!(parse_money_kopecks("0,5"), Some(50));
        assert_eq!(parse_money_kopecks("631 580.255"), Some(63_158_026));
    }

    #[test]
    fn money_rejects_non_numbers() {
        for value in ["", "—", "--", "X", "без акциза", "5%", "руб.", "abc 12"] {
            assert_eq!(parse_money_kopecks(value), None, "{value}");
        }
        assert_eq!(parse_money_kopecks("1,2,3"), None);
    }

    #[test]
    fn quantity_parsing_and_ambiguity() {
        assert_eq!(parse_quantity_milli("1,000").unwrap().milli, 1000);
        assert!(!parse_quantity_milli("1,000").unwrap().ambiguous);
        assert_eq!(parse_quantity_milli("2.5").unwrap().milli, 2500);
        let ambiguous = parse_quantity_milli("1.000").unwrap();
        assert_eq!(ambiguous.milli, 1000);
        assert!(ambiguous.ambiguous);
        assert_eq!(quantity_variants("1.000"), vec![1000, 1_000_000]);
        assert_eq!(quantity_variants("1,000"), vec![1000]);
        assert_eq!(parse_quantity_milli("12").unwrap().milli, 12_000);
    }

    #[test]
    fn four_decimal_prices_keep_their_precision() {
        assert_eq!(parse_price_ten_thousandths("1 885.2457"), Some(18_852_457));
        assert_eq!(parse_quantity_ten_thousandths("14.0000"), Some(140_000));
        assert!(has_more_than_two_decimals("1 885.2457"));
        assert!(!has_more_than_two_decimals("1 885.25"));
        assert!(!has_more_than_two_decimals("1 885"));
    }

    #[test]
    fn rates_parse_with_or_without_percent() {
        assert_eq!(parse_rate_hundredths("5%"), Some(500));
        assert_eq!(parse_rate_hundredths("20 %"), Some(2000));
        assert_eq!(parse_rate_hundredths("0"), Some(0));
        assert_eq!(parse_rate_hundredths("без акциза"), None);
    }

    #[test]
    fn formatting_roundtrips_visible_values() {
        assert_eq!(format_money(60_150_500), "601\u{a0}505.00");
        assert_eq!(format_quantity(1000), "1,000");
        assert_eq!(format_quantity(1_000_000), "1\u{a0}000,000");
    }
}
