//! The strategy rules inside the one order path (`order_entry::submit`).
//!
//! A strategy's orders get every check a cockpit order gets, plus:
//! - only the strategy's own principal may trade its portfolio;
//! - the strategy's state (Halted admits nothing; Reducing only reductions);
//! - its limits, per instrument, with a `risk_limits` row overriding them;
//!   strategy-wide notional defaults only price USD-like quotes;
//! - a price band around the live mark, and market-order notional from it.
//!
//! The mark is looked up before the order's transaction, so waiting for a first
//! quote never holds the strategy's row lock.

use std::time::Duration;

use sqlx::PgConnection;
use tracing::warn;
use uuid::Uuid;

use dataprovider::{InstrumentRef, Priority};
use gateway::md::MdHandle;

use crate::domain::orders::commands::SubmitOrder;
use crate::domain::orders::risk::{
    check_trading_state, evaluate, RiskLimits, RiskRejection,
};
#[cfg(test)]
use crate::domain::orders::risk::Exposure;
use crate::domain::orders::state::OrderSide;
use crate::marks::{Mark, MarkStore};
use crate::risk_engine::{check_portfolio_limits, PgRiskDataProvider, RiskDataProvider, RiskScope};

use super::Strategy;

/// How long an order waits for a first quote on an instrument nobody priced yet.
pub const HOLD_FOR_MARK: Duration = Duration::from_secs(2);

/// A mark older than this is no reference: the order waits for a fresh quote.
pub const MAX_MARK_AGE: Duration = Duration::from_secs(30);

/// How often a held order looks for its first quote.
const MARK_POLL: Duration = Duration::from_millis(20);

fn reject(code: &str, message: String) -> RiskRejection {
    RiskRejection { code: code.to_string(), message }
}

/// The market data gateway owner name for a strategy's interest.
pub fn md_owner(strategy_code: &str) -> String {
    format!("strategy:{strategy_code}")
}

/// A FIX order is only taken while its session is live: one still in flight
/// when the session ended would escape the disconnect cancel.
pub fn session_gate(origin: &crate::order_entry::Origin, live: bool) -> Result<(), RiskRejection> {
    match origin {
        crate::order_entry::Origin::Fix { .. } if !live => Err(reject("fix_session_ended", "FIX session ended".into())),
        _ => Ok(()),
    }
}

/// Only the strategy's own principal trades its portfolio.
pub fn may_trade(strategy: &Strategy, principal_id: Uuid) -> Result<(), RiskRejection> {
    if principal_id == strategy.principal_id {
        Ok(())
    } else {
        Err(reject("strategy_portfolio", format!("portfolio is traded by strategy {}", strategy.code)))
    }
}

#[cfg(test)]
pub fn check_state(
    strategy: &Strategy,
    side: OrderSide,
    quantity: f64,
    exposure: &Exposure,
) -> Result<(), RiskRejection> {
    check_trading_state(strategy.state, side, quantity, exposure)
}

/// The limits for one instrument: each field of its `risk_limits` row, else
/// the strategy's default for that field. A default notional limit is only
/// read in a USD-like quote; any other quote needs its own, except on a
/// `per_currency_notional` venue, where the default is dropped (no notional
/// check). A `band_exempt` venue gets no price band. Price band and
/// order-rate come from the strategy, never the per-instrument row.
pub fn effective_limits(strategy: &Strategy, override_row: Option<RiskLimits>, quote_currency: &str, rules: risk::VenueRules) -> Result<RiskLimits, RiskRejection> {
    let defaults = RiskLimits {
        price_band_pct: strategy.price_band_pct,
        max_orders_per_sec: strategy.max_orders_per_sec,
        ..strategy.limits
    };
    let overrides = override_row.unwrap_or_default();
    risk::resolve_limits(&defaults, &overrides, quote_currency, rules)
        .map_err(|e| RiskRejection { code: e.code, message: e.message })
}

/// A limit price more than `band_pct` percent from `mid` is rejected.
#[cfg(test)]
pub fn check_price_band(limit_price: Option<f64>, mid: f64, band_pct: f64) -> Result<(), RiskRejection> {
    crate::domain::orders::risk::check_price_band(limit_price, mid, band_pct)
}

/// A mark captured before admission can age while the scope lock is waited
/// on. Re-check it once admission actually runs; stale supplied data is a
/// rejection, not a silent skip — except on a `band_exempt` venue, which
/// trades without a mark anyway: there a stale one counts as none.
fn admission_mark(mark: Option<Mark>, band_exempt: bool) -> Result<Option<Mark>, RiskRejection> {
    let Some(mark) = mark else { return Ok(None) };
    let fresh = chrono::Utc::now()
        .signed_duration_since(mark.ts)
        .to_std()
        .map_or(true, |age| age <= MAX_MARK_AGE);
    if fresh {
        Ok(Some(mark))
    } else if band_exempt {
        Ok(None)
    } else {
        Err(reject(
            "no_reference_price",
            format!("reference price is older than {}s", MAX_MARK_AGE.as_secs()),
        ))
    }
}

#[derive(Debug)]
pub enum MarkLookup {
    Live(Mark),
    /// No feed prices this instrument at all.
    NotCovered,
    TimedOut,
}

/// The live mark for `inst`, subscribing it for `owner` and waiting up to
/// `timeout` for a first quote when there is none yet.
pub async fn reference_mark(marks: &MarkStore, md: &MdHandle, owner: &str, inst: &InstrumentRef, covered: bool, timeout: Duration) -> MarkLookup {
    if !covered {
        return MarkLookup::NotCovered;
    }
    md.subscribe(owner, Priority::Orders, vec![inst.clone()]);
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let fresh = marks
            .get(inst.id)
            .filter(|m| chrono::Utc::now().signed_duration_since(m.ts).to_std().map_or(true, |age| age <= MAX_MARK_AGE));
        if let Some(mark) = fresh {
            return MarkLookup::Live(mark);
        }
        if tokio::time::Instant::now() >= deadline {
            return MarkLookup::TimedOut;
        }
        tokio::time::sleep(MARK_POLL).await;
    }
}

/// Whether any feed this build ships prices `inst`.
pub fn covered(inst: &InstrumentRef) -> bool {
    crate::feeds::all().iter().any(|f| dataprovider::covers(*f, inst))
}

/// The mark a strategy order is checked against, looked up before its
/// transaction: `Ok(None)` when no feed covers the instrument. A `band_exempt`
/// venue never holds or refuses an order for lack of a quote: it takes the mark
/// if there is one (and subscribes for the next order) and otherwise goes on
/// without.
pub async fn reference(state: &crate::app_state::AppState, strategy: &Strategy, inst: &InstrumentRef, band_exempt: bool) -> Result<Option<Mark>, RiskRejection> {
    let owner = md_owner(&strategy.code);
    reference_or_skip(state.marks(), &state.market_data().handle(), &owner, inst, covered(inst), band_exempt, HOLD_FOR_MARK).await
}

async fn reference_or_skip(marks: &MarkStore, md: &MdHandle, owner: &str, inst: &InstrumentRef, covered: bool, band_exempt: bool, hold: Duration) -> Result<Option<Mark>, RiskRejection> {
    let hold = if band_exempt { Duration::ZERO } else { hold };
    match reference_mark(marks, md, owner, inst, covered, hold).await {
        MarkLookup::Live(m) => Ok(Some(m)),
        MarkLookup::NotCovered => {
            warn!(owner, instrument_id = inst.id, "no feed prices this instrument; price band and market-order notional skipped");
            Ok(None)
        }
        MarkLookup::TimedOut if band_exempt => Ok(None),
        MarkLookup::TimedOut => Err(reject("no_reference_price", format!("no reference price within {}s", HOLD_FOR_MARK.as_secs()))),
    }
}

/// Every strategy check for one order, inside its transaction. `strategy` is
/// the row as locked by `strategies::by_portfolio`.
pub async fn check(
    tx: &mut PgConnection,
    strategy: &Strategy,
    cmd: &SubmitOrder,
    quote_currency: &str,
    rules: risk::VenueRules,
    mark: Option<Mark>,
    contract_size: f64,
    marks: &MarkStore,
    exclude_order: Option<uuid::Uuid>,
) -> Result<(), crate::risk_engine::RiskCheckError> {
    use crate::risk_engine::RiskCheckError;
    let scope = RiskScope { portfolio_id: strategy.portfolio_id, instrument_id: &cmd.instrument_id };
    let mut provider = PgRiskDataProvider::with_marks(tx, marks.clone()).excluding(exclude_order);
    let portfolio = provider.portfolio_risk(strategy.portfolio_id).await?;
    // Lock order: the portfolio lock, then the risk_limits row (a roll does the same).
    if crate::risk_engine::has_order_limits(&portfolio.limits) {
        provider.lock_portfolio(strategy.portfolio_id).await?;
    }
    let row = provider.risk_config(&scope).await?;
    let exposure = provider.exposure(&scope).await?;

    // The strictest of instrument, strategy and portfolio state wins.
    let state = row
        .as_ref()
        .map_or(strategy.state, |r| r.trading_state.strictest(strategy.state))
        .strictest(portfolio.state);
    let limits = effective_limits(strategy, row.map(|r| r.limits), quote_currency, rules)
        .map_err(RiskCheckError::Rejected)?;

    let mark = admission_mark(mark, rules.band_exempt).map_err(RiskCheckError::Rejected)?;
    let mid = mark.map(|m| m.mid());

    check_trading_state(state, cmd.side, cmd.quantity, &exposure).map_err(RiskCheckError::Rejected)?;
    check_portfolio_limits(&mut provider, strategy.portfolio_id, cmd, contract_size, mid, &portfolio, &exposure).await?;

    let input = risk::RiskInput {
        order: risk::OrderInput {
            side: match cmd.side {
                OrderSide::Buy => risk::Side::Buy,
                OrderSide::Sell => risk::Side::Sell,
            },
            quantity: cmd.quantity,
            limit_price: cmd.limit_price,
            multiplier: contract_size,
        },
        exposure,
        limits,
        state,
        valuation: risk::Valuation {
            order_price: crate::risk_engine::order_price(cmd, mid),
            position_price: mid,
            reference_price: mid,
        },
    };
    evaluate(&input).map_err(RiskCheckError::Rejected)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::domain::orders::risk::TradingState;
    use crate::marks::MarkStore;
    use crate::strategies::tests::sample;

    fn limits(max_order_notional: Option<f64>) -> RiskLimits {
        RiskLimits { max_order_qty: None, max_order_notional, max_position_qty: None, max_position_notional: None, ..RiskLimits::default() }
    }

    #[test]
    fn a_halted_strategy_admits_nothing() {
        let mut s = sample("s", "S", "OMS");
        s.state = TradingState::Halted;
        let e = check_state(&s, OrderSide::Sell, 5.0, &Exposure::default()).unwrap_err();
        assert_eq!(e.code, "trading_halted");
    }

    #[test]
    fn reducing_orders_reserve_working_sells() {
        let mut s = sample("s", "S", "OMS");
        s.state = TradingState::Reducing;
        let exposure = Exposure {
            position_qty: 10.0,
            working_buy_qty: 0.0,
            working_sell_qty: 6.0,
        };

        let e = check_state(&s, OrderSide::Sell, 5.0, &exposure).unwrap_err();

        assert_eq!(e.code, "trading_reducing");
    }

    #[test]
    fn a_mark_that_ages_while_queued_is_refused() {
        let stale = Mark {
            bid: 99.0,
            ask: 101.0,
            last: None,
            ts: chrono::Utc::now() - chrono::Duration::minutes(5),
            source: "TEST",
            delayed: false,
        };
        let fresh = Mark { ts: chrono::Utc::now(), ..stale };

        let e = admission_mark(Some(stale), false).unwrap_err();
        assert_eq!(e.code, "no_reference_price");
        assert!(admission_mark(Some(fresh), false).unwrap().is_some());
        assert!(admission_mark(None, false).unwrap().is_none());
    }

    /// The strictest state wins, and the portfolio's counts.
    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn strategy_order_in_halted_portfolio_is_refused() {
        use crate::risk_engine::RiskCheckError;
        let pool = crate::authz_schema_tests::migrated_db().await;
        let state = crate::strategies::test_support::state(pool.clone());
        let code = crate::strategies::test_support::seed_strategy(&pool).await;
        state.strategies().reload(&pool).await.unwrap();
        let s = state.strategies().by_code(&code).unwrap();
        assert_eq!(s.state, TradingState::Active);
        let cmd = crate::domain::orders::commands::SubmitOrder {
            order_id: Uuid::new_v4().to_string(),
            client_order_id: "c-1".into(),
            portfolio_id: s.portfolio_id.to_string(),
            account_id: Uuid::new_v4().to_string(),
            instrument_id: "1".into(),
            side: OrderSide::Buy,
            order_type: crate::domain::orders::state::OrderType::Limit,
            time_in_force: crate::domain::orders::state::TimeInForce::Day,
            limit_price: Some(10.0),
            stop_price: None,
            trail_amount: None,
            trail_percent: None,
            quantity: 1.0,
            parent_order_id: None,
            spread_price: false,
            reduce_only: false,
            post_only: false,
        };
        let run = |pool: sqlx::PgPool, s: Strategy, cmd: crate::domain::orders::commands::SubmitOrder| async move {
            let mut tx = pool.begin().await.unwrap();
            check(&mut tx, &s, &cmd, "USD", risk::VenueRules::default(), None, 1.0, &MarkStore::new(), None).await
        };
        assert!(run(pool.clone(), s.clone(), cmd.clone()).await.is_ok());
        let mut conn = pool.acquire().await.unwrap();
        crate::portfolio_risk::set_state(&mut conn, s.portfolio_id, TradingState::Halted, Some("manual")).await.unwrap();
        drop(conn);
        match run(pool.clone(), s.clone(), cmd).await {
            Err(RiskCheckError::Rejected(r)) => assert_eq!(r.code, "trading_halted"),
            other => panic!("expected trading_halted, got {other:?}"),
        }
        crate::strategies::test_support::drop_strategy(&pool, &code).await;
    }

    /// A buy stop far above the mark is valued at its stop price, not the mark.
    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_strategy_stop_is_valued_at_its_stop_price() {
        use crate::domain::orders::state::{OrderType, TimeInForce};
        use crate::risk_engine::RiskCheckError;
        let pool = crate::authz_schema_tests::migrated_db().await;
        let state = crate::strategies::test_support::state(pool.clone());
        let code = crate::strategies::test_support::seed_strategy(&pool).await;
        state.strategies().reload(&pool).await.unwrap();
        let mut s = state.strategies().by_code(&code).unwrap();
        s.limits.max_order_notional = Some(500.0);
        let marks = MarkStore::new();
        marks.set(7, 99.0, 101.0, None, "TEST", false);
        let mark = marks.get(7);
        let cmd = crate::domain::orders::commands::SubmitOrder {
            order_id: Uuid::new_v4().to_string(),
            client_order_id: "c-1".into(),
            portfolio_id: s.portfolio_id.to_string(),
            account_id: Uuid::new_v4().to_string(),
            instrument_id: "7".into(),
            side: OrderSide::Buy,
            order_type: OrderType::Stop,
            time_in_force: TimeInForce::Day,
            limit_price: None,
            stop_price: Some(200.0),
            trail_amount: None,
            trail_percent: None,
            quantity: 3.0,
            parent_order_id: None,
            spread_price: false,
            reduce_only: false,
            post_only: false,
        };
        // 3 x mark 100 = 300 passes; 3 x stop 200 = 600 breaches the 500 cap.
        let mut tx = pool.begin().await.unwrap();
        let r = check(&mut tx, &s, &cmd, "USD", risk::VenueRules::default(), mark, 1.0, &marks, None).await;
        tx.rollback().await.unwrap();
        match r {
            Err(RiskCheckError::Rejected(r)) => assert_eq!(r.code, "max_order_notional"),
            other => panic!("expected max_order_notional, got {other:?}"),
        }
        crate::strategies::test_support::drop_strategy(&pool, &code).await;
    }

    #[test]
    fn the_cockpit_cannot_trade_a_strategy_portfolio() {
        let mut s = sample("s", "S", "OMS");
        s.principal_id = Uuid::new_v4();
        let e = may_trade(&s, Uuid::new_v4()).unwrap_err();
        assert_eq!(e.code, "strategy_portfolio");
        assert!(e.message.contains("strategy s"));
        assert!(may_trade(&s, s.principal_id).is_ok());
    }

    #[test]
    fn defaults_do_not_price_a_non_usd_quote() {
        let mut s = sample("s", "S", "OMS");
        s.limits = limits(Some(10_000.0));
        let e = effective_limits(&s, None, "BTC", risk::VenueRules::default()).unwrap_err();
        assert_eq!(e.message, "no notional limit for quote currency BTC");
        let per_currency = risk::VenueRules { per_currency_notional: true, ..Default::default() };
        assert_eq!(effective_limits(&s, None, "EUR", per_currency).unwrap().max_order_notional, None);
        assert_eq!(effective_limits(&s, Some(limits(Some(5.0))), "BTC", risk::VenueRules::default()).unwrap().max_order_notional, Some(5.0));
        assert_eq!(effective_limits(&s, None, "USDT", risk::VenueRules::default()).unwrap().max_order_notional, Some(10_000.0));
    }

    #[test]
    fn an_override_row_replaces_only_the_fields_it_sets() {
        let mut s = sample("s", "S", "OMS");
        s.limits = RiskLimits { max_order_qty: Some(7.0), ..limits(Some(10_000.0)) };
        let qty_only = RiskLimits { max_order_qty: Some(1.0), ..limits(None) };
        // A non-USD quote whose notional would fall back to the default is refused.
        assert!(effective_limits(&s, Some(qty_only), "BTC", risk::VenueRules::default()).is_err());
        // A USD-like quote keeps the default notional beside the overridden quantity.
        let merged = effective_limits(&s, Some(qty_only), "USDT", risk::VenueRules::default()).unwrap();
        assert_eq!((merged.max_order_qty, merged.max_order_notional), (Some(1.0), Some(10_000.0)));
        // A non-USD quote with its own notional keeps the default quantity.
        let merged = effective_limits(&s, Some(limits(Some(0.5))), "BTC", risk::VenueRules::default()).unwrap();
        assert_eq!((merged.max_order_qty, merged.max_order_notional), (Some(7.0), Some(0.5)));
    }

    #[test]
    fn a_band_exempt_venue_gets_no_strategy_band() {
        let mut s = sample("s", "S", "OMS");
        s.price_band_pct = Some(5.0);
        assert_eq!(effective_limits(&s, None, "USD", risk::VenueRules::default()).unwrap().price_band_pct, Some(5.0));
        assert_eq!(effective_limits(&s, None, "USD", risk::VenueRules { band_exempt: true, ..Default::default() }).unwrap().price_band_pct, None);
    }

    #[test]
    fn a_stale_mark_is_dropped_for_a_band_exempt_venue_and_refused_elsewhere() {
        let stale = Mark { bid: 99.0, ask: 101.0, last: None, ts: chrono::Utc::now() - chrono::Duration::minutes(5), source: "TEST", delayed: false };
        assert_eq!(admission_mark(Some(stale), false).unwrap_err().code, "no_reference_price");
        assert!(admission_mark(Some(stale), true).unwrap().is_none());
    }

    #[test]
    fn a_fix_order_after_its_session_ended_is_refused() {
        let fix = crate::order_entry::Origin::Fix { cl_ord_id: "c1".into() };
        assert_eq!(session_gate(&fix, false).unwrap_err().code, "fix_session_ended");
        assert!(session_gate(&fix, true).is_ok());
        assert!(session_gate(&crate::order_entry::Origin::Api, false).is_ok());
    }

    #[tokio::test]
    async fn a_stale_mark_is_waited_past() {
        let marks = MarkStore::new();
        marks.set_at(7, 99.0, 101.0, chrono::Utc::now() - chrono::Duration::minutes(5));
        let lookup = reference_mark(&marks, &md(), "strategy:s", &held(7), true, Duration::from_millis(50)).await;
        assert!(matches!(lookup, MarkLookup::TimedOut), "{lookup:?}");
    }

    #[tokio::test]
    async fn a_band_exempt_order_is_not_held_or_refused_for_a_missing_quote() {
        let marks = MarkStore::new();
        let hold = Duration::from_millis(50);
        let refused = reference_or_skip(&marks, &md(), "strategy:s", &held(7), true, false, hold).await.unwrap_err();
        assert_eq!(refused.code, "no_reference_price");
        let started = std::time::Instant::now();
        let exempt = reference_or_skip(&marks, &md(), "strategy:s", &held(7), true, true, Duration::from_secs(30)).await;
        assert!(matches!(exempt, Ok(None)), "{exempt:?}");
        assert!(started.elapsed() < Duration::from_secs(5));
        marks.set(7, 99.0, 101.0, None, "TEST", false);
        let live = reference_or_skip(&marks, &md(), "strategy:s", &held(7), true, true, hold).await;
        assert_eq!(live.unwrap().map(|m| m.mid()), Some(100.0));
    }

    #[test]
    fn the_band_rejects_a_price_too_far_from_mid() {
        assert!(check_price_band(Some(104.0), 100.0, 5.0).is_ok());
        let e = check_price_band(Some(106.0), 100.0, 5.0).unwrap_err();
        assert_eq!(e.code, "price_band");
        assert!(check_price_band(None, 100.0, 5.0).is_ok());
    }

    fn held(id: i64) -> dataprovider::InstrumentRef {
        dataprovider::InstrumentRef { id, symbol: "BTCUSDT".into(), instrument_class: None, asset_class: None, venue: Some("BINANCE".into()) }
    }

    fn md() -> gateway::md::MdHandle {
        gateway::md::MarketDataGateway::new(gateway::stream_health::StreamHealthRegistry::new()).0.handle()
    }

    #[tokio::test]
    async fn an_order_waits_for_the_first_quote() {
        let marks = MarkStore::new();
        let later = marks.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            later.set(7, 99.0, 101.0, None, "TEST", false);
        });
        match reference_mark(&marks, &md(), "strategy:s", &held(7), true, Duration::from_secs(2)).await {
            MarkLookup::Live(m) => assert_eq!(m.mid(), 100.0),
            other => panic!("expected a live mark, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn no_quote_within_the_timeout_is_timed_out() {
        let lookup = reference_mark(&MarkStore::new(), &md(), "strategy:s", &held(7), true, Duration::from_millis(50)).await;
        assert!(matches!(lookup, MarkLookup::TimedOut));
    }

    #[tokio::test]
    async fn an_uncovered_instrument_is_not_waited_for() {
        let lookup = reference_mark(&MarkStore::new(), &md(), "strategy:s", &held(7), false, Duration::from_secs(5)).await;
        assert!(matches!(lookup, MarkLookup::NotCovered));
    }
}
