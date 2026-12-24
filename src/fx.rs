//! Rates into a portfolio's base currency, from the prices of pair instruments.
//!
//! The OMS keeps no FX table. A rate from `X` into base `B` comes from a spot
//! instrument that trades one against the other:
//! - direct: quoted in `B` with symbol `XB` (`EURUSD`, `EUR/USD`, `EUR-USD`)
//!   or the bare symbol `X` (an IBKR cash pair): the rate is its price;
//! - inverse: quoted in `X` with symbol `BX` or `B`: the rate is 1 / price.
//!
//! The price is the valuation ladder's (mid, else last trade, else last
//! close). A direct pair wins over an inverse one, then the lowest instrument
//! id. No pair, or no price for any pair, means no rate: the amount stays
//! unconverted and says so. Nothing is guessed: USDT is not taken to be USD.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use sqlx::Row;

use crate::app_state::AppState;
use crate::money::{Converter, Rate};
use crate::pricing::{PricingError, Priced};
use crate::valuation::Valuation;

/// A spot instrument that may price a pair.
#[derive(Debug, Clone, PartialEq)]
pub struct PairCandidate {
    pub id: i64,
    pub symbol: String,
    pub currency: String,
    pub venue: Option<String>,
}

/// Upper case with separators removed: `eur/usd` → `EURUSD`.
fn norm(symbol: &str) -> String {
    symbol.chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_ascii_uppercase()
}

/// How `c` converts `from` into `base`, if it does.
fn direction(c: &PairCandidate, from: &str, base: &str) -> Option<bool> {
    let s = norm(&c.symbol);
    if c.currency == base && (s == format!("{from}{base}") || s == from) {
        Some(false) // direct
    } else if c.currency == from && (s == format!("{base}{from}") || s == base) {
        Some(true) // inverse
    } else {
        None
    }
}

/// The best rate for `from` into `base` among `candidates`, given their prices.
pub fn pick_rate(from: &str, base: &str, candidates: &[PairCandidate], prices: &HashMap<i64, Priced>) -> Option<Rate> {
    let mut found: Vec<(bool, i64, Rate)> = candidates
        .iter()
        .filter_map(|c| {
            let inverse = direction(c, from, base)?;
            let Valuation::Priced { price, as_of, step, source, .. } = &prices.get(&c.id)?.valuation else { return None };
            if !(price.is_finite() && *price > 0.0) {
                return None;
            }
            let rate = if inverse { 1.0 / price } else { *price };
            // "EURUSD · IBKR_TWS · mid", or "USDJPY (inverted) · …" for 1 ÷ the price.
            let pair = if inverse { format!("{} (inverted)", c.symbol) } else { c.symbol.clone() };
            let source = format!("{pair} · {source} · {}", crate::pricing::step_str(*step));
            Some((inverse, c.id, Rate { rate, as_of: *as_of, source }))
        })
        .collect();
    found.sort_by_key(|(inverse, id, _)| (*inverse, *id));
    found.into_iter().next().map(|(_, _, r)| r)
}

/// A [`Converter`] into `base` for `currencies`. Without a base currency,
/// one that converts nothing.
pub async fn converter(
    state: &AppState,
    base: Option<&str>,
    currencies: &[String],
    now: DateTime<Utc>,
) -> Result<Converter, PricingError> {
    let Some(base) = base else { return Ok(Converter::without_base()) };
    let mut needed: Vec<String> = currencies.iter().filter(|c| c.as_str() != base).cloned().collect();
    needed.sort();
    needed.dedup();
    if needed.is_empty() {
        return Ok(Converter::new(base.to_string(), HashMap::new()));
    }

    let rows = sqlx::query(
        "SELECT id, symbol, currency, venue FROM instrument \
         WHERE instrument_class = 'SPOT' AND status = 'ACTIVE' AND (currency = $1 OR currency = ANY($2)) \
         ORDER BY id",
    )
    .bind(base)
    .bind(&needed)
    .fetch_all(state.pool())
    .await
    .map_err(PricingError::from)?;
    let candidates: Vec<PairCandidate> = rows
        .iter()
        .map(|r| PairCandidate { id: r.get("id"), symbol: r.get("symbol"), currency: r.get("currency"), venue: r.get("venue") })
        .filter(|c| needed.iter().any(|from| direction(c, from, base).is_some()))
        .collect();
    if candidates.is_empty() {
        return Ok(Converter::new(base.to_string(), HashMap::new()));
    }

    let ids: Vec<(i64, Option<String>)> = candidates.iter().map(|c| (c.id, c.venue.clone())).collect();
    let prices = crate::pricing::price_all(state, &ids, now).await?;
    let rates = needed
        .iter()
        .filter_map(|from| pick_rate(from, base, &candidates, &prices).map(|r| (from.clone(), r)))
        .collect();
    Ok(Converter::new(base.to_string(), rates))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::valuation::Step;

    fn at() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-24T10:00:00Z").unwrap().with_timezone(&Utc)
    }

    fn cand(id: i64, symbol: &str, currency: &str) -> PairCandidate {
        PairCandidate { id, symbol: symbol.into(), currency: currency.into(), venue: None }
    }

    fn priced(p: f64) -> Priced {
        Priced {
            valuation: Valuation::Priced {
                price: p,
                step: Step::Mid,
                source: "TEST".into(),
                delayed: false,
                as_of: at(),
                close_date: None,
                at_close: false,
            },
            prev_close: None,
        }
    }

    #[test]
    fn a_direct_pair_gives_its_price() {
        let c = [cand(1, "EUR/USD", "USD")];
        let r = pick_rate("EUR", "USD", &c, &HashMap::from([(1, priced(1.08))])).unwrap();
        assert_eq!((r.rate, r.source.as_str()), (1.08, "EUR/USD · TEST · mid"));
    }

    #[test]
    fn an_ibkr_cash_pair_is_the_bare_currency_quoted_in_the_base() {
        let c = [cand(4, "EUR", "USD")];
        assert_eq!(pick_rate("EUR", "USD", &c, &HashMap::from([(4, priced(1.1))])).unwrap().rate, 1.1);
    }

    #[test]
    fn an_inverse_pair_is_turned_round() {
        let c = [cand(2, "USDJPY", "JPY")];
        let r = pick_rate("JPY", "USD", &c, &HashMap::from([(2, priced(150.0))])).unwrap();
        assert!((r.rate - 1.0 / 150.0).abs() < 1e-12);
        assert_eq!(r.source, "USDJPY (inverted) · TEST · mid");
    }

    #[test]
    fn a_direct_pair_wins_over_an_inverse_one() {
        let c = [cand(1, "USDUSDT", "USDT"), cand(9, "USDTUSD", "USD")];
        let p = HashMap::from([(1, priced(1.0005)), (9, priced(0.9998))]);
        assert_eq!(pick_rate("USDT", "USD", &c, &p).unwrap().rate, 0.9998);
    }

    #[test]
    fn a_pair_without_a_price_gives_no_rate() {
        let c = [cand(1, "EURUSD", "USD")];
        let none = Priced { valuation: Valuation::NoPrice { reason: "no quote".into() }, prev_close: None };
        assert!(pick_rate("EUR", "USD", &c, &HashMap::from([(1, none)])).is_none());
        assert!(pick_rate("EUR", "USD", &c, &HashMap::new()).is_none());
    }

    #[test]
    fn unrelated_instruments_are_never_a_rate() {
        // BTCUSD is quoted in USD but converts BTC, not EUR; AAPL is no pair at all.
        let c = [cand(1, "BTCUSD", "USD"), cand(2, "AAPL", "USD")];
        let p = HashMap::from([(1, priced(60_000.0)), (2, priced(200.0))]);
        assert!(pick_rate("EUR", "USD", &c, &p).is_none());
    }
}
