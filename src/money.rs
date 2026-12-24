//! Money in the API: an amount with its currency, and the same amount in the
//! portfolio's base currency.
//!
//! Every money field a response returns is a [`Money`]. The server converts
//! each amount once, here, with one set of rates ([`Converter`]); the web
//! page, the Python client and exports read `base` and never convert anything
//! themselves.
//!
//! `Money` has no `Add`. Amounts in different currencies cannot be summed by
//! accident: a total is a [`BaseTotal`], which only takes `base` amounts in
//! its own currency and counts what it had to leave out.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::Serialize;

/// An amount in its own currency, with its value in the base currency.
#[derive(Debug, Clone, PartialEq, Serialize, utoipa::ToSchema)]
pub struct Money {
    pub amount: f64,
    pub currency: String,
    /// The amount in the portfolio's base currency. None when the portfolio
    /// has no base currency, or there is no rate from `currency` into it.
    pub base: Option<BaseAmount>,
}

/// An amount converted into the base currency, with the rate used.
#[derive(Debug, Clone, PartialEq, Serialize, utoipa::ToSchema)]
pub struct BaseAmount {
    pub amount: f64,
    pub currency: String,
    /// Units of the base currency per unit of the original currency.
    /// 1 when the amount is already in the base currency.
    pub rate: f64,
    /// When the rate was priced. None when no conversion was needed.
    pub rate_as_of: Option<DateTime<Utc>>,
    /// The pair the rate comes from (for example `USDTUSD`), with " (inverted)"
    /// when its price was turned round. None when no conversion was needed.
    pub rate_source: Option<String>,
}

/// One currency's rate into the base currency.
#[derive(Debug, Clone, PartialEq)]
pub struct Rate {
    pub rate: f64,
    pub as_of: DateTime<Utc>,
    pub source: String,
}

/// Turns amounts into [`Money`] with one base currency and one set of rates.
#[derive(Debug, Clone, Default)]
pub struct Converter {
    base: Option<String>,
    rates: HashMap<String, Rate>,
}

impl Converter {
    /// No base currency: every `Money` gets `base: None`.
    pub fn without_base() -> Self {
        Self::default()
    }

    /// A base currency and the rates into it. A currency missing from `rates`
    /// (other than the base itself) has no rate.
    pub fn new(base: String, rates: HashMap<String, Rate>) -> Self {
        Self { base: Some(base), rates }
    }

    pub fn money(&self, amount: f64, currency: &str) -> Money {
        let base = self.base.as_ref().and_then(|b| {
            if currency == b {
                return Some(BaseAmount { amount, currency: b.clone(), rate: 1.0, rate_as_of: None, rate_source: None });
            }
            self.rates.get(currency).map(|r| BaseAmount {
                amount: amount * r.rate,
                currency: b.clone(),
                rate: r.rate,
                rate_as_of: Some(r.as_of),
                rate_source: Some(r.source.clone()),
            })
        });
        Money { amount, currency: currency.to_string(), base }
    }
}

/// A running total in one base currency, built only from `base` amounts.
#[derive(Debug, Clone, PartialEq)]
pub struct BaseTotal {
    currency: String,
    amount: f64,
    /// Amounts left out because they had no base value.
    missing: u32,
}

impl BaseTotal {
    pub fn new(currency: &str) -> Self {
        Self { currency: currency.to_string(), amount: 0.0, missing: 0 }
    }

    /// Add `m`'s base amount. Returns false, and counts it as missing, when
    /// `m` has no base amount in this total's currency.
    pub fn add(&mut self, m: &Money) -> bool {
        self.add_mapped(m, |a| a)
    }

    /// Like [`BaseTotal::add`], with `f` applied to the base amount first
    /// (for example `f64::abs` for gross exposure).
    pub fn add_mapped(&mut self, m: &Money, f: impl Fn(f64) -> f64) -> bool {
        match &m.base {
            Some(b) if b.currency == self.currency => {
                self.amount += f(b.amount);
                true
            }
            _ => {
                self.missing += 1;
                false
            }
        }
    }

    pub fn amount(&self) -> f64 {
        self.amount
    }

    pub fn missing(&self) -> u32 {
        self.missing
    }
}

/// A field name that holds money: `*_pnl`, `*_value`, `*fee*`, `notional`,
/// `*_exposure`, `amount`. Prices (`*price*`, `avg_cost`, `mark`, `*_close`)
/// are not money; they stay in the instrument's currency.
#[cfg(test)]
pub fn looks_like_money(name: &str) -> bool {
    name.ends_with("_pnl")
        || name.ends_with("_value")
        || name.contains("fee")
        || name.contains("notional")
        || name.ends_with("_exposure")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usdt() -> Converter {
        let at = DateTime::parse_from_rfc3339("2026-12-24T10:00:00Z").unwrap().with_timezone(&Utc);
        Converter::new("USD".into(), HashMap::from([("USDT".to_string(), Rate { rate: 0.9998, as_of: at, source: "USDTUSD".into() })]))
    }

    #[test]
    fn an_amount_in_the_base_currency_keeps_its_value_at_rate_one() {
        let m = usdt().money(12.5, "USD");
        let b = m.base.unwrap();
        assert_eq!((b.amount, b.rate, b.currency.as_str()), (12.5, 1.0, "USD"));
        assert!(b.rate_as_of.is_none() && b.rate_source.is_none());
    }

    #[test]
    fn an_amount_with_a_rate_is_converted_and_says_where_from() {
        let m = usdt().money(100.0, "USDT");
        assert_eq!((m.amount, m.currency.as_str()), (100.0, "USDT"));
        let b = m.base.unwrap();
        assert!((b.amount - 99.98).abs() < 1e-9);
        assert_eq!(b.rate_source.as_deref(), Some("USDTUSD"));
    }

    #[test]
    fn no_rate_or_no_base_means_no_base_amount_never_a_guess() {
        assert!(usdt().money(5.0, "EUR").base.is_none());
        assert!(Converter::without_base().money(5.0, "USD").base.is_none());
    }

    #[test]
    fn a_total_adds_base_amounts_only_and_counts_the_rest() {
        let c = usdt();
        let mut t = BaseTotal::new("USD");
        assert!(t.add(&c.money(10.0, "USD")));
        assert!(t.add(&c.money(-100.0, "USDT")));
        assert!(!t.add(&c.money(1_000.0, "EUR")));
        assert!((t.amount() - (10.0 - 99.98)).abs() < 1e-9);
        assert_eq!(t.missing(), 1);
    }

    #[test]
    fn a_total_refuses_a_base_amount_in_another_currency() {
        let eur = Converter::new("EUR".into(), HashMap::new());
        let mut t = BaseTotal::new("USD");
        assert!(!t.add(&eur.money(3.0, "EUR")));
        assert_eq!((t.amount(), t.missing()), (0.0, 1));
    }
}
