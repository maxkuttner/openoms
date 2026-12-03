//! OCC option symbols: root + YYMMDD + C/P + strike x 1000 in 8 digits,
//! e.g. `SPY260918C00770000`. The root is not padded.

use chrono::NaiveDate;
use dataprovider::OptionKind;

pub fn symbol(underlying: &str, expiry: NaiveDate, right: OptionKind, strike: f64) -> String {
    let letter = match right {
        OptionKind::Call => 'C',
        OptionKind::Put => 'P',
    };
    let thousandths = (strike * 1000.0).round() as u64;
    format!("{underlying}{}{letter}{thousandths:08}", expiry.format("%y%m%d"))
}

/// Split an OCC symbol into (underlying, expiry, right, strike); `None` if it is not one.
pub fn parse(s: &str) -> Option<(String, NaiveDate, OptionKind, f64)> {
    // The tail is always 15 bytes: 6 date + 1 right + 8 strike.
    if !s.is_ascii() || s.len() < 16 {
        return None;
    }
    let (root, tail) = s.split_at(s.len() - 15);
    if !root.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    let (date, rest) = tail.split_at(6);
    let (letter, digits) = rest.split_at(1);
    let right = match letter {
        "C" => OptionKind::Call,
        "P" => OptionKind::Put,
        _ => return None,
    };
    if !date.bytes().all(|b| b.is_ascii_digit()) || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let expiry = NaiveDate::parse_from_str(date, "%y%m%d").ok()?;
    let strike = digits.parse::<u64>().ok()? as f64 / 1000.0;
    Some((root.to_string(), expiry, right, strike))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn occ_round_trips() {
        let expiry = NaiveDate::from_ymd_opt(2026, 9, 18).unwrap();
        let s = symbol("SPY", expiry, OptionKind::Call, 770.0);
        assert_eq!(s, "SPY260918C00770000");
        assert_eq!(parse(&s), Some(("SPY".to_string(), expiry, OptionKind::Call, 770.0)));
        let s = symbol("SPY", expiry, OptionKind::Put, 2.5);
        assert!(s.ends_with("P00002500"));
        assert_eq!(parse(&s), Some(("SPY".to_string(), expiry, OptionKind::Put, 2.5)));
    }

    #[test]
    fn occ_rejects_garbage() {
        assert_eq!(parse(""), None);
        assert_eq!(parse("SPY"), None);
        assert_eq!(parse("SPY260918X00770000"), None);
        assert_eq!(parse("SPY269918C00770000"), None);
        assert_eq!(parse("SPY260918C0077000"), None);
        assert_eq!(parse("260918C00770000"), None);
    }
}
