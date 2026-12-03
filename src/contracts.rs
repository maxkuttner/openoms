//! Contract store: every option or future a source lists lands as ONE
//! instrument per contract per market, so the Options tab, quotes and order
//! routing all point at the same row whichever source listed it.
//!
//! The identity is the market's: `(market venue, canonical symbol)`, where the
//! canonical symbol is the OCC symbol on the consolidated US options market and
//! the exchange's own symbol elsewhere. A source's own ids for the contract are
//! kept only as `broker_instrument` rows of the product that listed it.

use std::collections::HashMap;

use dataprovider::OptionKind;
use gateway::md::contracts::{ContractKindTag, ListedContract};
use gateway::md::occ;
use sqlx::PgPool;

use crate::derivative_markets::{DerivativeMarket, IdentityScheme};

/// How many contracts were new (`inserted`), and how many were already stored
/// (`existing`: their derivative row is refreshed, the instrument left as is).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct UpsertSummary {
    pub inserted: usize,
    pub existing: usize,
}

/// The contract's symbol on `market`: the OCC symbol on an OCC market (needs a
/// right and a strike), else the exchange's own symbol (required).
pub fn canonical_symbol(market: &DerivativeMarket, c: &ListedContract) -> Result<String, String> {
    match market.identity_scheme {
        IdentityScheme::Occ => {
            let (Some(right), Some(strike)) = (c.right, c.strike) else {
                return Err(format!("{} option on {} has no right or strike", market.venue, c.underlying_symbol));
            };
            // The option's own root (SPXW, AAPL1) when the source gives one.
            let root = c.option_root.as_deref().unwrap_or(&c.underlying_symbol);
            Ok(occ::symbol(&occ_root(root), c.expiry, right, strike))
        }
        IdentityScheme::Exchange => match &c.exchange_symbol {
            Some(symbol) if !symbol.is_empty() => Ok(symbol.clone()),
            _ => Err(format!("{} contract on {} has no exchange symbol", market.venue, c.underlying_symbol)),
        },
    }
}

/// The OCC root as OCC writes it: sources spell share classes `BRK.B` or
/// `BRK B`, OCC writes `BRKB`. The re-key migration (0034) strips the same.
pub(crate) fn occ_root(underlying: &str) -> String {
    underlying.chars().filter(|ch| *ch != '.' && *ch != ' ').collect()
}

/// What a new contract copies: an option its underlying's class and
/// currency, a future its root's (a root is a `future_root` row, not an
/// instrument).
#[derive(sqlx::FromRow, Clone)]
struct Defaults {
    asset_class: String,
    currency: String,
}

/// Store `contracts` that `market` lists: one instrument per (market venue,
/// canonical symbol), with its derivative row. Options are listed on
/// `underlying_id`; futures on their root (`underlying_id` is `None`).
/// `broker_code` is the listing product's broker, `None` for a data-only
/// vendor (it quotes by the canonical symbol, so it needs no mapping). A
/// contract without a canonical symbol, or without an underlying or root to
/// copy from, is skipped and logged.
pub async fn upsert(
    pool: &PgPool,
    market: &DerivativeMarket,
    underlying_id: Option<i64>,
    broker_code: Option<&str>,
    contracts: &[ListedContract],
) -> sqlx::Result<UpsertSummary> {
    let mut tx = pool.begin().await?;
    let underlying: Option<Defaults> = match underlying_id {
        Some(id) => Some(sqlx::query_as("SELECT asset_class, currency FROM instrument WHERE id = $1").bind(id).fetch_one(&mut *tx).await?),
        None => None,
    };
    let mut roots: HashMap<String, Option<Defaults>> = HashMap::new();

    let mut summary = UpsertSummary::default();
    for c in contracts {
        let symbol = match canonical_symbol(market, c) {
            Ok(symbol) => symbol,
            Err(why) => {
                tracing::warn!(%why, "listed contract skipped");
                continue;
            }
        };
        let defaults = match c.kind {
            ContractKindTag::Options => underlying.clone(),
            ContractKindTag::Futures => root_defaults(&mut tx, &mut roots, &c.underlying_symbol).await?,
        };
        let Some(defaults) = defaults else {
            tracing::warn!(symbol, underlying = %c.underlying_symbol, "listed contract skipped: no underlying or futures root to copy from");
            continue;
        };
        let (id, inserted) = upsert_instrument(&mut tx, market, &defaults, &symbol, c).await?;
        if inserted {
            summary.inserted += 1;
        } else {
            summary.existing += 1;
        }
        upsert_derivative(&mut tx, id, underlying_id, c).await?;
        if let Some(broker_code) = broker_code {
            map_for_broker(&mut tx, id, broker_code, &symbol, c).await?;
        }
    }
    tx.commit().await?;
    Ok(summary)
}

/// The `future_root` row a future copies from, read once per root.
async fn root_defaults(
    tx: &mut sqlx::PgConnection,
    roots: &mut HashMap<String, Option<Defaults>>,
    root: &str,
) -> sqlx::Result<Option<Defaults>> {
    if let Some(known) = roots.get(root) {
        return Ok(known.clone());
    }
    let row: Option<Defaults> = sqlx::query_as("SELECT asset_class, currency FROM future_root WHERE code = $1")
        .bind(root)
        .fetch_optional(&mut *tx)
        .await?;
    roots.insert(root.to_string(), row.clone());
    Ok(row)
}

/// Decimal places a tick needs: 0.25 -> 2, 0.0005 -> 4.
fn decimals(tick: f64) -> i32 {
    (0..=8).find(|p| ((tick * 10f64.powi(*p)).round() - tick * 10f64.powi(*p)).abs() < 1e-9).unwrap_or(8)
}

/// The instrument row for the contract, created if new. Returns its id and
/// whether it was created. An existing row keeps its fields.
async fn upsert_instrument(
    tx: &mut sqlx::PgConnection,
    market: &DerivativeMarket,
    defaults: &Defaults,
    symbol: &str,
    c: &ListedContract,
) -> sqlx::Result<(i64, bool)> {
    // Options quote in cents; a future ticks as its source says (cents when
    // it does not say).
    let (class, name, precision, increment) = match (c.kind, c.right, c.strike) {
        (ContractKindTag::Options, Some(right), Some(strike)) => {
            let right = match right {
                OptionKind::Call => "Call",
                OptionKind::Put => "Put",
            };
            ("OPTION", format!("{} {} {strike} {right}", c.underlying_symbol, c.expiry), 2, 0.01)
        }
        (ContractKindTag::Options, _, _) => ("OPTION", format!("{} {} option", c.underlying_symbol, c.expiry), 2, 0.01),
        (ContractKindTag::Futures, _, _) => {
            let tick = c.tick_size.unwrap_or(0.01);
            ("FUTURE", format!("{} {}", c.underlying_symbol, c.expiry), decimals(tick), tick)
        }
    };
    let contract_size = if c.multiplier > 0.0 { c.multiplier } else { 1.0 };
    let new_id: Option<i64> = sqlx::query_scalar(
        "INSERT INTO instrument (symbol, venue, name, asset_class, instrument_class, currency, status, \
                                 price_precision, price_increment, contract_size) \
         VALUES ($1, $2, $3, $4, $5, $6, 'ACTIVE', $7, $8, $9) \
         ON CONFLICT (symbol, venue) DO NOTHING RETURNING id",
    )
    .bind(symbol)
    .bind(&market.venue)
    .bind(name)
    .bind(&defaults.asset_class)
    .bind(class)
    .bind(&defaults.currency)
    .bind(precision)
    .bind(increment)
    .bind(contract_size)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(id) = new_id {
        return Ok((id, true));
    }
    let id = sqlx::query_scalar("SELECT id FROM instrument WHERE symbol = $1 AND venue = $2")
        .bind(symbol)
        .bind(&market.venue)
        .fetch_one(&mut *tx)
        .await?;
    Ok((id, false))
}

/// The contract's derivative row. An option links to its underlying; a future
/// links to its root through `underlying_symbol` only, as every futures
/// contract does (a root is not an instrument). A last trading instant the
/// source stated is kept; without one the expiry sweep derives it.
async fn upsert_derivative(tx: &mut sqlx::PgConnection, id: i64, underlying_id: Option<i64>, c: &ListedContract) -> sqlx::Result<()> {
    let linked_underlying = match c.kind {
        ContractKindTag::Options => underlying_id,
        ContractKindTag::Futures => None,
    };
    let option_kind = c.right.map(|right| match right {
        OptionKind::Call => "CALL",
        OptionKind::Put => "PUT",
    });
    sqlx::query(
        "INSERT INTO instrument_derivative (instrument_id, underlying_id, underlying_symbol, option_kind, strike_price, expiry_date, expires_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7) \
         ON CONFLICT (instrument_id) DO UPDATE SET \
            underlying_id = EXCLUDED.underlying_id, underlying_symbol = EXCLUDED.underlying_symbol, \
            option_kind = EXCLUDED.option_kind, strike_price = EXCLUDED.strike_price, expiry_date = EXCLUDED.expiry_date, \
            expires_at = COALESCE(EXCLUDED.expires_at, instrument_derivative.expires_at)",
    )
    .bind(id)
    .bind(linked_underlying)
    .bind(&c.underlying_symbol)
    .bind(option_kind)
    .bind(c.strike)
    .bind(c.expiry)
    .bind(c.expires_at)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// Remember the broker's own handle for the contract, when the source gave one,
/// so the broker's feed and routing find it. An existing mapping for this
/// broker is kept (routing may have stored a fuller one), except its native
/// id: when the broker now reports a different id for the same contract, the
/// stored one is stale (a re-issued conId) and is replaced.
async fn map_for_broker(
    tx: &mut sqlx::PgConnection,
    id: i64,
    broker_code: &str,
    canonical: &str,
    c: &ListedContract,
) -> sqlx::Result<()> {
    if c.provider_id.is_none() && c.provider_symbol.is_none() && c.exchange_symbol.is_none() {
        return Ok(());
    }
    let broker_symbol = c.provider_symbol.as_deref().or(c.exchange_symbol.as_deref()).unwrap_or(canonical);
    // No conflict target, so an existing row (this instrument and broker, or
    // this broker's symbol and exchange) skips this one instead of aborting
    // the transaction.
    let added = sqlx::query(
        "INSERT INTO broker_instrument (instrument_id, broker_code, broker_symbol, broker_exchange, native_id, is_tradeable) \
         VALUES ($1, $2, $3, $4, $5, true) ON CONFLICT DO NOTHING",
    )
    .bind(id)
    .bind(broker_code)
    .bind(broker_symbol)
    .bind(&c.provider_exchange)
    .bind(&c.provider_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if added == 0 {
        tracing::debug!(broker_code, broker_symbol, canonical, "broker mapping already present; kept");
        if let Some(native_id) = &c.provider_id {
            let refreshed = sqlx::query(
                "UPDATE broker_instrument SET native_id = $3 \
                 WHERE instrument_id = $1 AND broker_code = $2 AND native_id IS DISTINCT FROM $3",
            )
            .bind(id)
            .bind(broker_code)
            .bind(native_id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if refreshed > 0 {
                tracing::info!(broker_code, canonical, native_id, "broker reports a new id for the contract; updated");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::derivative_markets::MarketKind;
    use chrono::NaiveDate;

    /// The re-key migration, run by the test inside a transaction it rolls back.
    const REKEY_SQL: &str = include_str!("../db/migrations/ods/public/0034_REKEY_US_OPTIONS.sql");

    fn opra() -> DerivativeMarket {
        DerivativeMarket {
            venue: "OPRA".into(),
            kind: MarketKind::Options,
            label: "US listed options".into(),
            underlying_asset_classes: vec!["EQUITY".into(), "INDEX".into()],
            underlying_venues: Some(vec!["XNAS".into(), "XNYS".into()]),
            own_roots: false,
            identity_scheme: IdentityScheme::Occ,
        }
    }

    fn exchange_futures() -> DerivativeMarket {
        DerivativeMarket {
            venue: "XCME".into(),
            kind: MarketKind::Futures,
            label: "Chicago Mercantile Exchange".into(),
            underlying_asset_classes: vec![],
            underlying_venues: None,
            own_roots: true,
            identity_scheme: IdentityScheme::Exchange,
        }
    }

    fn expiry() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 18).unwrap()
    }

    fn call(underlying: &str, strike: f64) -> ListedContract {
        ListedContract {
            kind: ContractKindTag::Options,
            underlying_symbol: underlying.into(),
            option_root: None,
            expiry: expiry(),
            right: Some(OptionKind::Call),
            strike: Some(strike),
            multiplier: 100.0,
            exchange_symbol: None,
            provider_id: None,
            provider_symbol: None,
            provider_exchange: None,
            tick_size: None,
            expires_at: None,
        }
    }

    fn future(root: &str, exchange_symbol: Option<&str>) -> ListedContract {
        ListedContract {
            kind: ContractKindTag::Futures,
            underlying_symbol: root.into(),
            option_root: None,
            expiry: expiry(),
            right: None,
            strike: None,
            multiplier: 50.0,
            exchange_symbol: exchange_symbol.map(str::to_string),
            provider_id: None,
            provider_symbol: None,
            provider_exchange: None,
            tick_size: None,
            expires_at: None,
        }
    }

    #[test]
    fn occ_market_uses_the_occ_symbol() {
        assert_eq!(canonical_symbol(&opra(), &call("SPY", 770.0)).unwrap(), "SPY261218C00770000");
        // Share classes: the OCC root has no dot or space, however a source spells it.
        assert_eq!(canonical_symbol(&opra(), &call("BRK.B", 500.0)).unwrap(), "BRKB261218C00500000");
        assert_eq!(canonical_symbol(&opra(), &call("BRK B", 500.0)).unwrap(), "BRKB261218C00500000");
        // An option without a right or strike has no OCC symbol.
        // A weekly's own root wins over the underlying's symbol.
        let mut weekly = call("SPX", 5000.0);
        weekly.option_root = Some("SPXW".into());
        assert_eq!(canonical_symbol(&opra(), &weekly).unwrap(), "SPXW261218C05000000");
        let mut no_strike = call("SPY", 770.0);
        no_strike.strike = None;
        assert!(canonical_symbol(&opra(), &no_strike).is_err());
    }

    #[test]
    fn exchange_scheme_requires_exchange_symbol() {
        assert_eq!(canonical_symbol(&exchange_futures(), &future("ES", Some("ESZ6"))).unwrap(), "ESZ6");
        assert!(canonical_symbol(&exchange_futures(), &future("ES", None)).is_err());
        assert!(canonical_symbol(&exchange_futures(), &future("ES", Some(""))).is_err());
    }

    async fn test_pool() -> PgPool {
        let url = std::env::var("OMS_TEST_DATABASE_URL").expect("set OMS_TEST_DATABASE_URL to a disposable database");
        sqlx::postgres::PgPoolOptions::new().max_connections(2).connect(&url).await.unwrap()
    }

    /// A root no other test uses: OCC roots are letters and digits.
    fn unique_root() -> String {
        format!("Z{}", &uuid::Uuid::new_v4().simple().to_string()[..7]).to_uppercase()
    }

    async fn spot(pool: &PgPool, symbol: &str, venue: &str) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO public.instrument (symbol, venue, name, asset_class, instrument_class, currency, price_precision, price_increment) \
             VALUES ($1, $2, $1, 'EQUITY', 'SPOT', 'USD', 2, 0.01) RETURNING id",
        )
        .bind(symbol)
        .bind(venue)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// Delete the test's contracts on the underlying, then the underlying.
    async fn cleanup(pool: &PgPool, underlying_id: i64) {
        sqlx::query(
            "DELETE FROM public.instrument WHERE id IN \
               (SELECT instrument_id FROM public.instrument_derivative WHERE underlying_id = $1)",
        )
        .bind(underlying_id)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query("DELETE FROM public.instrument WHERE id = $1").bind(underlying_id).execute(pool).await.unwrap();
    }

    async fn mappings(pool: &PgPool, instrument_id: i64) -> Vec<(String, String, Option<String>)> {
        sqlx::query_as(
            "SELECT broker_code, broker_symbol, native_id FROM public.broker_instrument \
             WHERE instrument_id = $1 ORDER BY broker_code",
        )
        .bind(instrument_id)
        .fetch_all(pool)
        .await
        .unwrap()
    }

    /// A futures root is not an instrument: a future takes its asset class and
    /// currency from its `future_root` row, and its tick, last trading instant
    /// and routing exchange from the source.
    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn a_future_takes_its_roots_class_and_the_sources_terms() {
        let pool = test_pool().await;
        let root = unique_root();
        sqlx::query(
            "INSERT INTO public.future_root (code, venue, name, asset_class, currency, broker_symbol, broker_exchange, \
                                             contract_months, roll_offset_days, roll_warn_days) \
             VALUES ($1, 'XCME', 'Test root', 'COMMODITY', 'USD', $1, 'CME', 'HMUZ', 8, 3)",
        )
        .bind(&root)
        .execute(&pool)
        .await
        .unwrap();
        let symbol = format!("{root}Z6");
        let at = expiry().and_hms_opt(14, 30, 0).unwrap().and_utc();
        let mut listed = future(&root, Some(&symbol));
        listed.provider_id = Some("990077001".into());
        listed.provider_exchange = Some("CME".into());
        listed.tick_size = Some(0.25);
        listed.expires_at = Some(at);
        let summary = upsert(&pool, &exchange_futures(), None, Some("IBKR_TWS"), &[listed.clone()]).await.unwrap();
        assert_eq!(summary, UpsertSummary { inserted: 1, existing: 0 });
        assert_eq!(upsert(&pool, &exchange_futures(), None, Some("IBKR_TWS"), &[listed]).await.unwrap().existing, 1);

        let (id, class, asset, precision, increment, size, under, expires): (i64, String, String, i32, f64, f64, String, Option<chrono::DateTime<chrono::Utc>>) =
            sqlx::query_as(
                "SELECT i.id, i.instrument_class, i.asset_class, i.price_precision, i.price_increment::float8, \
                        i.contract_size::float8, d.underlying_symbol, d.expires_at \
                 FROM public.instrument i JOIN public.instrument_derivative d ON d.instrument_id = i.id \
                 WHERE i.symbol = $1 AND i.venue = 'XCME'",
            )
            .bind(&symbol)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!((class.as_str(), asset.as_str(), precision, increment, size), ("FUTURE", "COMMODITY", 2, 0.25, 50.0));
        assert_eq!((under.as_str(), expires), (root.as_str(), Some(at)));
        let route: (String, Option<String>, Option<String>) = sqlx::query_as(
            "SELECT broker_symbol, broker_exchange, native_id FROM public.broker_instrument WHERE instrument_id = $1 AND broker_code = 'IBKR_TWS'",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(route, (symbol.clone(), Some("CME".into()), Some("990077001".into())));

        sqlx::query("DELETE FROM public.instrument WHERE id = $1").bind(id).execute(&pool).await.unwrap();
        sqlx::query("DELETE FROM public.future_root WHERE code = $1").bind(&root).execute(&pool).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn same_contract_from_two_sources_is_one_instrument() {
        let pool = test_pool().await;
        let root = unique_root();
        let under = spot(&pool, &root, "XNAS").await;
        let occ = format!("{root}261218C00200000");

        // Source A knows the contract by its OCC symbol, source B by its own id.
        let mut from_a = call(&root, 200.0);
        from_a.exchange_symbol = Some(occ.clone());
        let mut from_b = call(&root, 200.0);
        from_b.provider_id = Some("4711".into());
        let a = upsert(&pool, &opra(), Some(under), Some("TSTA"), &[from_a]).await.unwrap();
        let b = upsert(&pool, &opra(), Some(under), Some("TSTB"), &[from_b]).await.unwrap();
        assert_eq!(a, UpsertSummary { inserted: 1, existing: 0 });
        assert_eq!(b, UpsertSummary { inserted: 0, existing: 1 });

        let rows: Vec<(i64, String, String)> = sqlx::query_as(
            "SELECT i.id, i.venue, i.instrument_class FROM public.instrument i \
             JOIN public.instrument_derivative d ON d.instrument_id = i.id WHERE d.underlying_id = $1",
        )
        .bind(under)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), 1, "one instrument for the contract");
        let (id, venue, class) = rows[0].clone();
        assert_eq!((venue.as_str(), class.as_str()), ("OPRA", "OPTION"));
        let symbol: String = sqlx::query_scalar("SELECT symbol FROM public.instrument WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(symbol, occ);

        let (kind, strike, exp, size): (String, f64, NaiveDate, f64) = sqlx::query_as(
            "SELECT d.option_kind, d.strike_price::float8, d.expiry_date, i.contract_size::float8 \
             FROM public.instrument_derivative d JOIN public.instrument i ON i.id = d.instrument_id \
             WHERE d.instrument_id = $1",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((kind.as_str(), strike, exp, size), ("CALL", 200.0, expiry(), 100.0));

        assert_eq!(
            mappings(&pool, id).await,
            vec![("TSTA".into(), occ.clone(), None), ("TSTB".into(), occ.clone(), Some("4711".into()))],
            "both sources' mappings on the one instrument"
        );
        cleanup(&pool, under).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn upsert_is_idempotent() {
        let pool = test_pool().await;
        let root = unique_root();
        let under = spot(&pool, &root, "XNAS").await;
        let mut contracts = vec![call(&root, 100.0), call(&root, 105.0)];
        contracts[0].provider_id = Some("1".into());
        contracts[1].provider_id = Some("2".into());

        let first = upsert(&pool, &opra(), Some(under), Some("TSTA"), &contracts).await.unwrap();
        let second = upsert(&pool, &opra(), Some(under), Some("TSTA"), &contracts).await.unwrap();
        assert_eq!(first, UpsertSummary { inserted: 2, existing: 0 });
        assert_eq!(second, UpsertSummary { inserted: 0, existing: 2 });

        let (instruments, maps): (i64, i64) = sqlx::query_as(
            "SELECT count(DISTINCT d.instrument_id), count(b.id) FROM public.instrument_derivative d \
             LEFT JOIN public.broker_instrument b ON b.instrument_id = d.instrument_id WHERE d.underlying_id = $1",
        )
        .bind(under)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((instruments, maps), (2, 2));
        cleanup(&pool, under).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn an_existing_broker_mapping_is_kept_but_takes_a_new_native_id() {
        let pool = test_pool().await;
        let root = unique_root();
        let under = spot(&pool, &root, "XNAS").await;
        let mut first = call(&root, 100.0);
        first.provider_id = Some("111".into());
        let mut later = call(&root, 100.0);
        later.provider_id = Some("222".into());

        upsert(&pool, &opra(), Some(under), Some("TSTA"), &[first]).await.unwrap();
        let summary = upsert(&pool, &opra(), Some(under), Some("TSTA"), &[later]).await.unwrap();
        assert_eq!(summary, UpsertSummary { inserted: 0, existing: 1 });
        let id: i64 = sqlx::query_scalar("SELECT instrument_id FROM public.instrument_derivative WHERE underlying_id = $1")
            .bind(under)
            .fetch_one(&pool)
            .await
            .unwrap();
        let occ = format!("{root}261218C00100000");
        // One row still, its symbol kept; the broker's newer id replaces the stale one.
        assert_eq!(mappings(&pool, id).await, vec![("TSTA".into(), occ, Some("222".into()))]);
        cleanup(&pool, under).await;
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn a_weekly_root_is_its_own_contract_on_the_same_underlying() {
        let pool = test_pool().await;
        let root = unique_root();
        let under = spot(&pool, &root, "XNAS").await;
        let standard = call(&root, 200.0);
        let mut weekly = call(&root, 200.0);
        weekly.option_root = Some(format!("{root}W"));

        let summary = upsert(&pool, &opra(), Some(under), None, &[standard, weekly]).await.unwrap();
        assert_eq!(summary, UpsertSummary { inserted: 2, existing: 0 });
        let symbols: Vec<String> = sqlx::query_scalar(
            "SELECT i.symbol FROM public.instrument i JOIN public.instrument_derivative d ON d.instrument_id = i.id \
             WHERE d.underlying_id = $1 ORDER BY i.symbol",
        )
        .bind(under)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(symbols, vec![format!("{root}261218C00200000"), format!("{root}W261218C00200000")]);
        cleanup(&pool, under).await;
    }

    /// An option row (call, strike 200, 2026-12-18) with its derivative row.
    async fn option(
            tx: &mut sqlx::PgConnection,
            symbol: &str,
            venue: &str,
            underlying_id: i64,
            underlying: &str,
        ) -> i64 {
            let id: i64 = sqlx::query_scalar(
                "INSERT INTO public.instrument (symbol, venue, name, asset_class, instrument_class, currency, price_precision, price_increment, contract_size) \
                 VALUES ($1, $2, $1, 'EQUITY', 'OPTION', 'USD', 2, 0.01, 100) RETURNING id",
            )
            .bind(symbol)
            .bind(venue)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO public.instrument_derivative (instrument_id, underlying_id, underlying_symbol, option_kind, strike_price, expiry_date) \
                 VALUES ($1, $2, $3, 'CALL', 200, '2026-12-18')",
            )
            .bind(id)
            .bind(underlying_id)
            .bind(underlying)
            .execute(&mut *tx)
            .await
            .unwrap();
            id
        }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn rekey_migration_merges_duplicate_options() {
        let pool = test_pool().await;
        let root = unique_root();
        let occ = format!("{root}261218C00200000");
        // Everything happens in one transaction that is rolled back: the
        // migration touches every option in the database.
        let mut tx = pool.begin().await.unwrap();
        // The position trigger names its outbox table without a schema.
        sqlx::query("SET LOCAL search_path TO public, oms").execute(&mut *tx).await.unwrap();

        let spot_in = |symbol: String, venue: &'static str| {
            sqlx::query_scalar::<_, i64>(
                "INSERT INTO public.instrument (symbol, venue, name, asset_class, instrument_class, currency, price_precision, price_increment) \
                 VALUES ($1, $2, $1, 'EQUITY', 'SPOT', 'USD', 2, 0.01) RETURNING id",
            )
            .bind(symbol)
            .bind(venue)
        };
        let under = spot_in(root.clone(), "XNAS").fetch_one(&mut *tx).await.unwrap();
        let london = spot_in(format!("{root}L"), "XLON").fetch_one(&mut *tx).await.unwrap();

        // Two rows for the same contract, as two brokers once stored it; and one
        // option on a London underlying, which is not a US-listed option.
        let keep = option(&mut tx, &format!("{root}  261218C00200000"), "XNAS", under, &root).await;
        let lose = option(&mut tx, &occ, "OPRA", under, &root).await;
        let foreign = option(&mut tx, &format!("{root}L DEC26 200 C"), "XLON", london, &format!("{root}L")).await;

        // Both brokers' mappings, one broker on both rows (the winner's row stays).
        // The loser's native id for the shared broker is copied onto the kept row.
        for (id, broker, symbol, native) in [
            (keep, "TSTA", format!("{root}-A"), None),
            (lose, "TSTA", format!("{root}-A2"), Some("N2")),
            (lose, "TSTB", format!("{root}-B"), None),
        ] {
            sqlx::query("INSERT INTO public.broker_instrument (instrument_id, broker_code, broker_symbol, native_id) VALUES ($1, $2, $3, $4)")
                .bind(id)
                .bind(broker)
                .bind(symbol)
                .bind(native)
                .execute(&mut *tx)
                .await
                .unwrap();
        }
        // Positions of a merged contract are dropped (the kept one too, where the
        // portfolio held both): boot rebuilds them from the repointed fills.
        let (p1, p2, p3) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        for p in [p1, p2, p3] {
            sqlx::query("INSERT INTO oms.portfolio (id, code, name, status) VALUES ($1, $2, $2, 'ACTIVE')")
                .bind(p)
                .bind(p.to_string())
                .execute(&mut *tx)
                .await
                .unwrap();
        }
        for (portfolio, id, qty) in [(p1, keep, 1), (p1, lose, 2), (p2, lose, 3), (p3, keep, 5)] {
            sqlx::query("INSERT INTO oms.position (portfolio_id, instrument_id, net_qty) VALUES ($1, $2, $3)")
                .bind(portfolio)
                .bind(id.to_string())
                .bind(qty)
                .execute(&mut *tx)
                .await
                .unwrap();
        }

        sqlx::raw_sql(REKEY_SQL).execute(&mut *tx).await.unwrap();
        // Idempotent: a second run changes nothing.
        sqlx::raw_sql(REKEY_SQL).execute(&mut *tx).await.unwrap();

        let rows: Vec<(i64, String, String)> = sqlx::query_as(
            "SELECT i.id, i.venue, i.symbol FROM public.instrument i \
             JOIN public.instrument_derivative d ON d.instrument_id = i.id \
             WHERE d.underlying_id IN ($1, $2) ORDER BY i.id",
        )
        .bind(under)
        .bind(london)
        .fetch_all(&mut *tx)
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![
                (keep, "OPRA".to_string(), occ.clone()),
                (foreign, "XLON".to_string(), format!("{root}L DEC26 200 C")),
            ],
            "duplicates merged onto the lower id, re-keyed to OPRA + OCC; the London option untouched"
        );

        let maps: Vec<(i64, String, String, Option<String>)> = sqlx::query_as(
            "SELECT instrument_id, broker_code, broker_symbol, native_id FROM public.broker_instrument \
             WHERE instrument_id IN ($1, $2) ORDER BY broker_code",
        )
        .bind(keep)
        .bind(lose)
        .fetch_all(&mut *tx)
        .await
        .unwrap();
        assert_eq!(
            maps,
            vec![
                (keep, "TSTA".into(), format!("{root}-A"), Some("N2".into())),
                (keep, "TSTB".into(), format!("{root}-B"), None)
            ]
        );

        let positions: Vec<(uuid::Uuid, String, i64)> = sqlx::query_as(
            "SELECT portfolio_id, instrument_id, net_qty::bigint FROM oms.position \
             WHERE portfolio_id IN ($1, $2, $3) ORDER BY net_qty",
        )
        .bind(p1)
        .bind(p2)
        .bind(p3)
        .fetch_all(&mut *tx)
        .await
        .unwrap();
        // Only the portfolio that held the kept row alone keeps its position.
        assert_eq!(positions, vec![(p3, keep.to_string(), 5)], "merged ones are rebuilt at boot from the fills");

        tx.rollback().await.unwrap();
    }

    /// An install whose oms schema predates some tables (here: no bars, alerts
    /// or reported fills yet) still runs the re-key: each table is checked on
    /// its own, not just `oms.position`.
    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn rekey_runs_without_the_newer_oms_tables() {
        // A database of its own: dropping shared tables would block other tests.
        let pool = crate::authz_schema_tests::migrated_db().await;
        sqlx::raw_sql("DROP TABLE oms.market_bar_fetch, oms.market_bar, oms.alert, oms.reported_fill CASCADE")
            .execute(&pool)
            .await
            .unwrap();
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SET LOCAL search_path TO public, oms").execute(&mut *tx).await.unwrap();
        sqlx::raw_sql(REKEY_SQL).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn rekey_keeps_weekly_roots_apart() {
        let pool = test_pool().await;
        // OCC roots are at most 6 characters: a 5-character root and its weekly.
        let root = unique_root()[..5].to_string();
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SET LOCAL search_path TO public, oms").execute(&mut *tx).await.unwrap();
        let under: i64 = sqlx::query_scalar(
            "INSERT INTO public.instrument (symbol, venue, name, asset_class, instrument_class, currency, price_precision, price_increment) \
             VALUES ($1, 'XNAS', $1, 'INDEX', 'SPOT', 'USD', 2, 0.01) RETURNING id",
        )
        .bind(&root)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        // As IBKR stores them: OSI symbols with the root padded to 6, both on the
        // same underlying with the same expiry, right and strike.
        let standard = option(&mut tx, &format!("{root:<6}261218C00200000"), "XNAS", under, &root).await;
        let weekly = option(&mut tx, &format!("{root}W261218C00200000"), "XNAS", under, &root).await;

        sqlx::raw_sql(REKEY_SQL).execute(&mut *tx).await.unwrap();

        let rows: Vec<(i64, String, String)> = sqlx::query_as(
            "SELECT i.id, i.venue, i.symbol FROM public.instrument i \
             JOIN public.instrument_derivative d ON d.instrument_id = i.id WHERE d.underlying_id = $1 ORDER BY i.id",
        )
        .bind(under)
        .fetch_all(&mut *tx)
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![
                (standard, "OPRA".to_string(), format!("{root}261218C00200000")),
                (weekly, "OPRA".to_string(), format!("{root}W261218C00200000")),
            ],
            "the weekly keeps its own root"
        );
        tx.rollback().await.unwrap();
    }
}
