//! Derivatives markets (reference data): which markets list options or futures,
//! and which instruments each one covers. Later code uses this to decide which
//! tabs an instrument gets and where its contracts come from.

use sqlx::PgPool;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarketKind {
    Options,
    Futures,
}

/// How a market names its contracts: the OCC symbol (consolidated US options)
/// or the exchange's own symbol.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentityScheme {
    Occ,
    Exchange,
}

#[derive(Clone, Debug)]
pub struct DerivativeMarket {
    pub venue: String,
    pub kind: MarketKind,
    pub label: String,
    pub underlying_asset_classes: Vec<String>,
    /// `None` = any venue.
    pub underlying_venues: Option<Vec<String>>,
    /// The market lists contracts on its own futures roots.
    pub own_roots: bool,
    pub identity_scheme: IdentityScheme,
}

/// What we need to know about an instrument to find its markets.
///
/// `future_root` is `Some(root)` when the instrument is a futures root or one
/// of its contracts. A contract links to its root through
/// `instrument_derivative.underlying_symbol` (the root code); a root itself is
/// a `future_root` row, so its own code is the root.
pub struct UnderlyingInfo {
    pub asset_class: String,
    pub instrument_class: String,
    pub venue: String,
    pub future_root: Option<String>,
}

#[derive(sqlx::FromRow)]
struct MarketRow {
    venue: String,
    kind: String,
    label: String,
    underlying_asset_classes: Vec<String>,
    underlying_venues: Option<Vec<String>>,
    own_roots: bool,
    identity_scheme: String,
}

impl MarketRow {
    fn into_market(self) -> Option<DerivativeMarket> {
        let kind = match self.kind.as_str() {
            "options" => MarketKind::Options,
            "futures" => MarketKind::Futures,
            other => {
                tracing::warn!(venue = %self.venue, kind = %other, "derivative_market row has unknown kind; skipped");
                return None;
            }
        };
        let identity_scheme = match self.identity_scheme.as_str() {
            "occ" => IdentityScheme::Occ,
            "exchange" => IdentityScheme::Exchange,
            other => {
                tracing::warn!(venue = %self.venue, scheme = %other, "derivative_market row has unknown identity scheme; skipped");
                return None;
            }
        };
        Some(DerivativeMarket {
            venue: self.venue,
            kind,
            label: self.label,
            underlying_asset_classes: self.underlying_asset_classes,
            underlying_venues: self.underlying_venues,
            own_roots: self.own_roots,
            identity_scheme,
        })
    }
}

/// The explicit `derivative_market` rows, plus a futures market and an options
/// market (options on futures) for every venue that has futures roots but no
/// explicit row of that kind. The futures
/// markets are derived because `future_root` is filled by seed scripts after
/// the migrations run, so a migration cannot seed them.
pub async fn load(pool: &PgPool) -> sqlx::Result<Vec<DerivativeMarket>> {
    let rows: Vec<MarketRow> = sqlx::query_as(
        "SELECT venue, kind, label, underlying_asset_classes, underlying_venues,
                own_roots, identity_scheme
           FROM public.derivative_market ORDER BY venue, kind",
    )
    .fetch_all(pool)
    .await?;
    let mut markets: Vec<DerivativeMarket> = rows.into_iter().filter_map(MarketRow::into_market).collect();

    let root_venues: Vec<(String, String)> = sqlx::query_as(
        "SELECT DISTINCT v.code, v.name
           FROM public.future_root r JOIN public.venue v ON v.code = r.venue
          ORDER BY v.code",
    )
    .fetch_all(pool)
    .await?;
    for (venue, name) in root_venues {
        // Futures on the venue's roots, and options on those futures.
        for kind in [MarketKind::Futures, MarketKind::Options] {
            if markets.iter().any(|m| m.venue == venue && m.kind == kind) {
                continue;
            }
            let label = match kind {
                MarketKind::Futures => name.clone(),
                MarketKind::Options => format!("{name} options"),
            };
            markets.push(DerivativeMarket {
                venue: venue.clone(),
                kind,
                label,
                underlying_asset_classes: vec![],
                underlying_venues: None,
                own_roots: true,
                identity_scheme: IdentityScheme::Exchange,
            });
        }
    }
    Ok(markets)
}

/// The markets that list contracts for this instrument.
pub fn markets_for<'a>(markets: &'a [DerivativeMarket], inst: &UnderlyingInfo) -> Vec<&'a DerivativeMarket> {
    markets.iter().filter(|m| matches(m, inst)).collect()
}

fn matches(market: &DerivativeMarket, inst: &UnderlyingInfo) -> bool {
    match market.kind {
        // Options on futures: the venue's own options market, for its roots and contracts.
        MarketKind::Options if market.own_roots => {
            inst.future_root.is_some() && inst.venue == market.venue
        }
        MarketKind::Options => {
            // An option has no options of its own.
            inst.instrument_class != "OPTION"
                && market.underlying_asset_classes.contains(&inst.asset_class)
                && market.underlying_venues.as_ref().is_none_or(|v| v.contains(&inst.venue))
        }
        // Futures: only a root (or one of its contracts), on the market's own venue.
        MarketKind::Futures => inst.future_root.is_some() && inst.venue == market.venue,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn xcme_futures() -> DerivativeMarket {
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

    fn info(asset_class: &str, class: &str, venue: &str, root: Option<&str>) -> UnderlyingInfo {
        UnderlyingInfo {
            asset_class: asset_class.into(),
            instrument_class: class.into(),
            venue: venue.into(),
            future_root: root.map(String::from),
        }
    }

    fn venues_of(found: Vec<&DerivativeMarket>) -> Vec<String> {
        found.iter().map(|m| format!("{}/{:?}", m.venue, m.kind)).collect()
    }

    #[test]
    fn us_equity_matches_the_options_market() {
        let markets = [opra(), xcme_futures()];
        let found = markets_for(&markets, &info("EQUITY", "SPOT", "XNAS", None));
        assert_eq!(venues_of(found), vec!["OPRA/Options"]);
    }

    #[test]
    fn an_option_never_has_options() {
        let markets = [opra(), xcme_futures()];
        assert!(markets_for(&markets, &info("EQUITY", "OPTION", "XNAS", None)).is_empty());
    }

    #[test]
    fn fx_spot_matches_nothing() {
        let markets = [opra(), xcme_futures()];
        assert!(markets_for(&markets, &info("FX", "SPOT", "XOFF", None)).is_empty());
    }

    #[test]
    fn a_futures_root_matches_its_venues_futures_market() {
        let markets = [opra(), xcme_futures()];
        let found = markets_for(&markets, &info("INDEX", "FUTURE", "XCME", Some("ES")));
        assert_eq!(venues_of(found), vec!["XCME/Futures"]);
    }

    #[test]
    fn a_futures_root_matches_its_venues_options_market_too() {
        // Options on futures: the venue's own options market, derived like its futures market.
        let mut xcme_options = xcme_futures();
        xcme_options.kind = MarketKind::Options;
        let markets = [opra(), xcme_futures(), xcme_options];
        let found = markets_for(&markets, &info("INDEX", "FUTURE", "XCME", Some("ES")));
        assert_eq!(venues_of(found), vec!["XCME/Futures", "XCME/Options"]);
    }

    #[test]
    fn an_index_spot_matches_options_not_futures() {
        let markets = [opra(), xcme_futures()];
        let found = markets_for(&markets, &info("INDEX", "SPOT", "XNYS", None));
        assert_eq!(venues_of(found), vec!["OPRA/Options"]);
    }

    async fn test_pool() -> PgPool {
        let url = std::env::var("OMS_TEST_DATABASE_URL").expect("set OMS_TEST_DATABASE_URL");
        sqlx::postgres::PgPoolOptions::new().max_connections(2).connect(&url).await.unwrap()
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn seed_has_opra_options() {
        let markets = load(&test_pool().await).await.unwrap();
        let opra = markets.iter().find(|m| m.venue == "OPRA" && m.kind == MarketKind::Options).unwrap();
        assert_eq!(opra.identity_scheme, IdentityScheme::Occ);
        assert!(opra.underlying_asset_classes.contains(&"EQUITY".to_string()));
        assert!(opra.underlying_venues.as_ref().unwrap().contains(&"XNAS".to_string()));
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn futures_markets_derive_from_roots() {
        let pool = test_pool().await;
        // A venue with one root and no explicit futures row.
        let code = format!("T{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        sqlx::query("INSERT INTO public.venue (code, name) VALUES ($1, 'Test Futures Exchange')")
            .bind(&code).execute(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO public.future_root (code, venue, name, asset_class, currency, broker_symbol,
                                             broker_exchange, contract_months, roll_offset_days, roll_warn_days)
             VALUES ($1, $2, 'Test root', 'INDEX', 'USD', $1, 'TEST', 'HMUZ', 8, 3)")
            .bind(&code).bind(&code).execute(&pool).await.unwrap();

        let markets = load(&pool).await.unwrap();
        let derived = markets.iter().find(|m| m.venue == code && m.kind == MarketKind::Futures).unwrap();
        assert_eq!(derived.label, "Test Futures Exchange");
        assert!(derived.own_roots);
        assert_eq!(derived.identity_scheme, IdentityScheme::Exchange);
        assert!(derived.underlying_asset_classes.is_empty());
        let options = markets.iter().find(|m| m.venue == code && m.kind == MarketKind::Options).unwrap();
        assert_eq!(options.label, "Test Futures Exchange options");
        assert!(options.own_roots);
        assert_eq!(options.identity_scheme, IdentityScheme::Exchange);

        sqlx::query("DELETE FROM public.future_root WHERE code = $1").bind(&code).execute(&pool).await.unwrap();
        sqlx::query("DELETE FROM public.venue WHERE code = $1").bind(&code).execute(&pool).await.unwrap();
    }
}
