//! Russian date normalization for invoice headers and tables.

/// Parse a date and return it as `DD.MM.YYYY`.
///
/// Supported inputs: `30.09.2026`, `30.09.26`, `30/09/2026`, `2026-09-30`,
/// `«30» сентября 2026`, `30 сентября 2026 года`. Invalid calendar days and
/// months are rejected instead of being silently normalized.
pub fn parse_date(raw: &str) -> Option<String> {
    let text = raw
        .replace(['«', '»', '“', '”', '"'], " ")
        .replace('\u{a0}', " ");
    let compact = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() {
        return None;
    }

    if let Some(date) = parse_numeric_date(&compact) {
        return Some(date);
    }
    if let Some(date) = parse_spaced_numeric_date(&compact) {
        return Some(date);
    }
    parse_long_date(&compact)
}

fn parse_spaced_numeric_date(value: &str) -> Option<String> {
    let tokens: Vec<&str> = value
        .split(|ch: char| !ch.is_ascii_digit())
        .filter(|token| !token.is_empty())
        .collect();
    if tokens.len() < 3 || tokens[0].len() > 2 || tokens[1].len() > 2 || tokens[2].len() != 4 {
        return None;
    }
    let day: u32 = tokens[0].parse().ok()?;
    let month: u32 = tokens[1].parse().ok()?;
    let year: u32 = tokens[2].parse().ok()?;
    if !valid_date(day, month, year) {
        return None;
    }
    Some(format!("{day:02}.{month:02}.{year:04}"))
}

/// Parse a date only when it is embedded in a longer cell/line.
pub fn find_date(raw: &str) -> Option<(String, String)> {
    // A cell that is exactly one date (possibly with «» and "года").
    if let Some(formatted) = parse_date(raw) {
        return Some((formatted, raw.trim().to_string()));
    }
    // Long form first: it contains words, so numeric scanning cannot see it.
    if let Some((start, end, formatted)) = find_long_date_span(raw) {
        return Some((formatted, raw[start..end].to_string()));
    }
    let bytes = raw.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if !bytes[index].is_ascii_digit() {
            index += 1;
            continue;
        }
        let start = index;
        while index < bytes.len()
            && (bytes[index].is_ascii_digit() || matches!(bytes[index], b'.' | b'/' | b'-'))
        {
            index += 1;
        }
        let token = &raw[start..index];
        if let Some(formatted) = parse_date(token) {
            return Some((formatted, token.to_string()));
        }
    }
    None
}

/// Compare two dates normalized with [`parse_date`].
pub fn dates_equal(left: &str, right: &str) -> bool {
    match (parse_date(left), parse_date(right)) {
        (Some(a), Some(b)) => a == b,
        _ => left.trim() == right.trim(),
    }
}

fn parse_numeric_date(value: &str) -> Option<String> {
    let token =
        value.trim_matches(|c: char| !c.is_ascii_digit() && c != '.' && c != '/' && c != '-');
    let separators = if token.contains('/') {
        '/'
    } else if token.contains('.') {
        '.'
    } else {
        '-'
    };
    let parts: Vec<&str> = token.split(separators).collect();
    if parts.len() != 3 {
        return None;
    }
    if parts.iter().any(|part| part.is_empty()) {
        return None;
    }

    let (day, month, year) = if parts[0].len() == 4 {
        // ISO YYYY-MM-DD.
        (parts[2], parts[1], parts[0])
    } else {
        (parts[0], parts[1], parts[2])
    };
    let day: u32 = day.parse().ok()?;
    let month: u32 = month.parse().ok()?;
    let year: u32 = year.parse().ok()?;
    let year = match year {
        0..=69 => year + 2000,
        70..=99 => year + 1900,
        other => other,
    };
    if !valid_date(day, month, year) {
        return None;
    }
    Some(format!("{day:02}.{month:02}.{year:04}"))
}

fn parse_long_date(value: &str) -> Option<String> {
    let lower = value.to_lowercase();
    let (day, month, year) = split_long_date(&lower)?;
    if !valid_date(day, month, year) {
        return None;
    }
    Some(format!("{day:02}.{month:02}.{year:04}"))
}

fn find_long_date_span(raw: &str) -> Option<(usize, usize, String)> {
    let lower = raw.to_lowercase();
    let bytes = lower.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if !bytes[index].is_ascii_digit() {
            index += 1;
            continue;
        }
        let start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        // Try windows ending a few characters after the month name.
        for end in (index..lower.len().min(index + 40)).step_by(1) {
            if !lower.is_char_boundary(end) {
                continue;
            }
            if let Some((day, month, year)) = split_long_date(&lower[start..end]) {
                if valid_date(day, month, year) {
                    return Some((start, end, format!("{day:02}.{month:02}.{year:04}")));
                }
            }
        }
        index += 1;
    }
    None
}

fn split_long_date(value: &str) -> Option<(u32, u32, u32)> {
    let tokens: Vec<String> = value
        .split(|ch: char| !ch.is_alphanumeric() && ch != 'ё')
        .filter(|token| !token.is_empty())
        .map(str::to_string)
        .collect();
    if tokens.len() < 3 {
        return None;
    }
    for (position, token) in tokens.iter().enumerate() {
        let Some(month) = month_number(token) else {
            continue;
        };
        let day = tokens[..position].iter().rev().find_map(|token| {
            token
                .parse::<u32>()
                .ok()
                .filter(|day| (1..=31).contains(day))
        })?;
        let year = tokens[position + 1..]
            .iter()
            .find_map(|token| token.parse::<u32>().ok().filter(|year| *year >= 1900))?;
        return Some((day, month, year));
    }
    None
}

fn month_number(token: &str) -> Option<u32> {
    Some(match token {
        "январь" | "января" | "январе" => 1,
        "февраль" | "февраля" | "феврале" => 2,
        "март" | "марта" | "марте" => 3,
        "апрель" | "апреля" | "апреле" => 4,
        "май" | "мая" | "мае" => 5,
        "июнь" | "июня" | "июне" => 6,
        "июль" | "июля" | "июле" => 7,
        "август" | "августа" | "августе" => 8,
        "сентябрь" | "сентября" | "сентябре" => 9,
        "октябрь" | "октября" | "октябре" => 10,
        "ноябрь" | "ноября" | "ноябре" => 11,
        "декабрь" | "декабря" | "декабре" => 12,
        _ => return None,
    })
}

fn valid_date(day: u32, month: u32, year: u32) -> bool {
    if !(1..=31).contains(&day) || !(1..=12).contains(&month) || !(1900..=2200).contains(&year) {
        return false;
    }
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    day <= days_in_month
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_dates_are_normalized() {
        assert_eq!(parse_date("30.09.2026").as_deref(), Some("30.09.2026"));
        assert_eq!(parse_date("30.09.26").as_deref(), Some("30.09.2026"));
        assert_eq!(parse_date("30/09/2026").as_deref(), Some("30.09.2026"));
        assert_eq!(parse_date("2026-09-30").as_deref(), Some("30.09.2026"));
    }

    #[test]
    fn long_russian_dates_are_normalized() {
        assert_eq!(
            parse_date("«30» сентября 2026").as_deref(),
            Some("30.09.2026")
        );
        assert_eq!(
            parse_date("30 сентября 2026 года").as_deref(),
            Some("30.09.2026")
        );
        assert_eq!(
            parse_date("« 30 » 09 2026 года").as_deref(),
            Some("30.09.2026")
        );
    }

    #[test]
    fn invalid_dates_are_rejected() {
        for value in [
            "31.02.2026",
            "32.01.2026",
            "30.13.2026",
            "2026-02-30",
            "abc",
        ] {
            assert_eq!(parse_date(value), None, "{value}");
        }
    }

    #[test]
    fn dates_are_found_inside_a_line() {
        let (value, raw) = find_date("Счет-фактура № 47 от 30 сентября 2026 г.").unwrap();
        assert_eq!(value, "30.09.2026");
        assert!(raw.contains("30 сентября 2026"));
        let (value, raw) = find_date("УПД № 47 от 30.09.2026").unwrap();
        assert_eq!(value, "30.09.2026");
        assert_eq!(raw, "30.09.2026");
    }

    #[test]
    fn equality_uses_normalized_dates() {
        assert!(dates_equal("30.09.2026", "«30» сентября 2026"));
        assert!(!dates_equal("30.09.2026", "01.10.2026"));
    }
}
