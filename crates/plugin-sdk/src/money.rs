//! Amounts in minor units (fen, cents), as the WIT types carry them, and their decimal text.

/// `2880` as `"28.80"`: two decimals, the minor units of CNY, USD and most currencies.
pub fn format(amount: i64) -> String {
    let sign = if amount < 0 { "-" } else { "" };
    let abs = amount.unsigned_abs();
    format!("{sign}{}.{:02}", abs / 100, abs % 100)
}

/// `"28.80"`, `"28.8"` or `"28"` as `2880`; `None` for anything else (no sign, no exponent,
/// at most two decimals).
pub fn parse(text: &str) -> Option<i64> {
    let (whole, fraction) = match text.split_once('.') {
        Some((whole, fraction)) => (whole, fraction),
        None => (text, ""),
    };
    if whole.is_empty()
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || fraction.len() > 2
        || !fraction.bytes().all(|b| b.is_ascii_digit())
        || (text.contains('.') && fraction.is_empty())
    {
        return None;
    }
    let whole: i64 = whole.parse().ok()?;
    let mut minor: i64 = if fraction.is_empty() {
        0
    } else {
        fraction.parse().ok()?
    };
    if fraction.len() == 1 {
        minor *= 10;
    }
    whole.checked_mul(100)?.checked_add(minor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amounts_round_trip() {
        assert_eq!(format(2880), "28.80");
        assert_eq!(format(5), "0.05");
        assert_eq!(format(-120), "-1.20");
        assert_eq!(format(0), "0.00");
        assert_eq!(parse("28.80"), Some(2880));
        assert_eq!(parse("28.8"), Some(2880));
        assert_eq!(parse("28"), Some(2800));
        assert_eq!(parse("0.05"), Some(5));
        for bad in ["", ".5", "5.", "1.234", "-1", "1e2", " 1", "1,00"] {
            assert_eq!(parse(bad), None, "{bad:?}");
        }
    }
}
