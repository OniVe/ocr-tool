//! Russian INN/KPP validation (FNS checksum algorithm).
//!
//! INN is 10 digits for organizations and 12 digits for individual
//! entrepreneurs; the last digit(s) are checksums. KPP has exactly 9 digits and
//! no checksum.

/// Validate a Russian INN (10 or 12 digits, FNS checksums).
pub fn inn_valid(value: &str) -> bool {
    let Some(digits) = digits_of(value) else {
        return false;
    };
    match digits.len() {
        10 => {
            let expected = control_digit(&digits[..9], &[2, 4, 10, 3, 5, 9, 4, 6, 8]);
            expected == Some(digit(&digits, 9))
        }
        12 => {
            let first = control_digit(&digits[..10], &[7, 2, 4, 10, 3, 5, 9, 4, 6, 8]);
            let second = control_digit(&digits[..11], &[3, 7, 2, 4, 10, 3, 5, 9, 4, 6, 8]);
            first == Some(digit(&digits, 10)) && second == Some(digit(&digits, 11))
        }
        _ => false,
    }
}

/// Validate a Russian KPP: exactly 9 digits.
pub fn kpp_valid(value: &str) -> bool {
    matches!(digits_of(value), Some(digits) if digits.len() == 9)
}

/// Remove spaces, dashes and other separators from an INN/KPP value.
pub fn normalize_tax_id(value: &str) -> String {
    value
        .chars()
        .filter(|ch| ch.is_ascii_digit())
        .collect::<String>()
}

fn digits_of(value: &str) -> Option<Vec<u8>> {
    let normalized = normalize_tax_id(value);
    if normalized.is_empty() {
        return None;
    }
    Some(
        normalized
            .bytes()
            .map(|byte| byte.saturating_sub(b'0'))
            .collect(),
    )
}

fn digit(digits: &[u8], index: usize) -> u8 {
    digits.get(index).copied().unwrap_or(0)
}

fn control_digit(digits: &[u8], weights: &[u8]) -> Option<u8> {
    if digits.len() != weights.len() {
        return None;
    }
    let sum: u32 = digits
        .iter()
        .zip(weights)
        .map(|(digit, weight)| *digit as u32 * *weight as u32)
        .sum();
    Some((sum % 11 % 10) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_ten_digit_inns() {
        for value in ["7701304585", "3808156861", "7708503727", "3805101448"] {
            assert!(inn_valid(value), "{value}");
        }
    }

    #[test]
    fn one_wrong_digit_breaks_the_checksum() {
        assert!(!inn_valid("7701304586"));
        assert!(!inn_valid("3808156862"));
        assert!(!inn_valid("770130458"));
        assert!(!inn_valid("77013045850"));
        assert!(!inn_valid("77013045a5"));
    }

    #[test]
    fn valid_and_invalid_twelve_digit_inns() {
        // Individual entrepreneurs from the public FNS examples.
        assert!(inn_valid("500100732259"));
        assert!(inn_valid("7830002293"));
        assert!(!inn_valid("500100732258"));
        assert!(!inn_valid("50010073225"));
    }

    #[test]
    fn kpp_is_nine_digits_without_checksum() {
        assert!(kpp_valid("771701001"));
        assert!(kpp_valid("381101001"));
        assert!(!kpp_valid("77170100"));
        assert!(!kpp_valid("7717010010"));
        assert!(!kpp_valid("77170100a"));
        assert!(!kpp_valid(""));
    }

    #[test]
    fn separators_are_removed() {
        assert_eq!(normalize_tax_id(" 7701 304 585 "), "7701304585");
        assert_eq!(
            normalize_tax_id("7701304585/771701001"),
            "7701304585771701001"
        );
        assert!(inn_valid("7701 304 585"));
    }
}
