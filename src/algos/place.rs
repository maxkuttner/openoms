//! Placement of an algo parent: the checks, the arrival price and the algo row.
//! Nothing is written here. `submit_inner` stores the row in the order's transaction.

use axum::http::StatusCode;
use chrono::{DateTime, Duration, TimeZone, Utc};

use super::schedule::{self, Kind, DEFAULT_SLICE_SECS};
use super::store::{Algo, State};
use super::volume;
use crate::app_state::AppState;
use crate::domain::orders::commands::SubmitOrder;
use crate::domain::orders::state::OrderType;
use crate::handlers::{internal, AlgoRequest, ApiError};
use crate::order_entry::Origin;
use crate::strategies::guard;
use crate::valuation::{session_close_instant, session_open_instant, trading_day};
use crate::venue_calendar::VenueCalendar;

/// What the order is, besides its own fields.
pub(crate) struct Context<'a> {
    pub origin: &'a Origin,
    pub strategy: bool,
    /// A leg of a roll, a bracket or an OCO pair, or a bracket entry.
    pub grouped: bool,
    /// The order carries an allocation plan.
    pub block: bool,
}

fn refuse(message: impl Into<String>) -> ApiError {
    ApiError { status: StatusCode::UNPROCESSABLE_ENTITY, message: message.into() }
}

/// An algo parent is a plain market or limit order from the API or the web.
pub(crate) fn refuse_unsupported(ctx: &Context, cmd: &SubmitOrder) -> Result<(), ApiError> {
    if !matches!(ctx.origin, Origin::Api) || ctx.strategy {
        return Err(refuse("an algo order can only come from the API or the web, not from FIX, a strategy or a flatten"));
    }
    if ctx.grouped {
        return Err(refuse("an algo order cannot be part of a bracket, an OCO pair or a roll"));
    }
    if ctx.block {
        return Err(refuse("an algo order cannot be a block order"));
    }
    if !matches!(cmd.order_type, OrderType::Market | OrderType::Limit)
        || cmd.stop_price.is_some()
        || cmd.trail_amount.is_some()
        || cmd.trail_percent.is_some()
    {
        return Err(refuse("an algo order must be a market or limit order"));
    }
    Ok(())
}

/// The price that measures slippage: the mid of a fresh two-sided mark, else the fresh last of a
/// mark with no quote. Returns the price and the time of the mark. Older than `MAX_MARK_AGE` is no price.
pub(crate) fn fresh_price(mark: Option<crate::marks::Mark>, now: DateTime<Utc>) -> Option<(f64, DateTime<Utc>)> {
    let mark = mark?;
    let fresh = now.signed_duration_since(mark.ts).to_std().map_or(true, |age| age <= guard::MAX_MARK_AGE);
    let px = if mark.is_two_sided() { Some(mark.mid()) } else { mark.last };
    px.filter(|p| fresh && p.is_finite() && *p > 0.0).map(|p| (p, mark.ts))
}

/// A venue without a calendar row is open all day.
pub(crate) fn always_open() -> VenueCalendar {
    VenueCalendar { tz: chrono_tz::UTC, open: None, close: None, holidays: Default::default(), closed: false }
}

/// The start of the venue session that holds `at`, or the next one. The VWAP curve starts there.
/// A 24/7 venue has UTC-day sessions. With no session in the next week, `at` itself.
pub(crate) fn session_start(cal: &VenueCalendar, at: DateTime<Utc>) -> DateTime<Utc> {
    if cal.is_24_7() {
        return Utc.from_utc_datetime(&at.date_naive().and_hms_opt(0, 0, 0).expect("midnight exists"));
    }
    let day = at.with_timezone(&cal.tz).date_naive();
    for k in 0..=7 {
        let d = day + Duration::days(k);
        if !cal.closed && trading_day(cal, d) && session_close_instant(Some(cal), d) > at {
            if let Some(open) = session_open_instant(cal, d) {
                return open;
            }
        }
    }
    at
}

/// Check an algo request and build its row. The row starts `running`; a held order sets `pending_approval`.
/// Refuses (422) before anything is written.
pub(crate) async fn check_and_arm(
    state: &AppState,
    ctx: &Context<'_>,
    req: &AlgoRequest,
    cmd: &SubmitOrder,
    venue: Option<&str>,
    now: DateTime<Utc>,
) -> Result<Algo, ApiError> {
    refuse_unsupported(ctx, cmd)?;
    let kind = Kind::parse(&req.kind).ok_or_else(|| refuse(format!("unknown algo kind: {}", req.kind)))?;
    let start_at = req.start_at.unwrap_or(now);
    let slice_secs = req.slice_secs.unwrap_or(DEFAULT_SLICE_SECS);
    schedule::validate(kind, cmd.quantity, start_at, req.end_at, now, req.participation, slice_secs).map_err(refuse)?;

    let instrument_id: i64 = cmd.instrument_id.parse().map_err(|e| internal("bad instrument id", e))?;
    let pool = state.pool();
    if kind == Kind::Pov
        && !volume::has_volume(pool, state.live_bars(), instrument_id, now).await.map_err(|e| internal("failed to read volume", e))?
    {
        return Err(refuse("no volume data for this instrument"));
    }
    let spread: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM future_spread WHERE instrument_id = $1)")
        .bind(instrument_id)
        .fetch_one(pool)
        .await
        .map_err(|e| internal("failed to read the instrument", e))?;
    if spread {
        return Err(refuse("an algo order cannot be a spread or multi-leg order"));
    }
    let (arrival_px, arrival_at) =
        fresh_price(state.marks().get_any(instrument_id), now).ok_or_else(|| refuse("no fresh price to measure slippage against"))?;

    let mut curve_source = None;
    if kind == Kind::Vwap {
        let cals = state.calendars().get(pool).await.map_err(|e| internal("failed to load venue calendars", e))?;
        let cal = venue.and_then(|v| cals.get(v)).cloned().unwrap_or_else(always_open);
        let (curve, source) = volume::curve(pool, instrument_id, &cal, now).await.map_err(|e| internal("failed to build the volume curve", e))?;
        let session = session_start(&cal, start_at);
        schedule::validate_vwap_window(&curve, session, req.end_at).map_err(refuse)?;
        if schedule::vwap_is_fallback(&curve, session, start_at, req.end_at) {
            tracing::warn!(instrument_id, "vwap window has no curve share: the schedule follows TWAP");
        }
        if source == "default" {
            tracing::info!(instrument_id, "vwap uses the built-in curve: too little volume history");
        }
        curve_source = Some(source.to_string());
    }

    Ok(Algo {
        order_id: cmd.order_id.parse().map_err(|e| internal("bad order id", e))?,
        kind,
        start_at,
        end_at: req.end_at,
        slice_secs,
        participation: req.participation,
        complete_at_end: req.complete_at_end.unwrap_or(false),
        price_cap: cmd.limit_price,
        arrival_px,
        arrival_at,
        curve_source,
        state: State::Running,
        reason: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::orders::state::{OrderSide, TimeInForce};
    use chrono::NaiveTime;

    fn cmd(order_type: OrderType) -> SubmitOrder {
        SubmitOrder {
            order_id: uuid::Uuid::new_v4().to_string(),
            client_order_id: "c".into(),
            portfolio_id: uuid::Uuid::new_v4().to_string(),
            account_id: uuid::Uuid::new_v4().to_string(),
            instrument_id: "1".into(),
            side: OrderSide::Buy,
            order_type,
            time_in_force: TimeInForce::Gtc,
            limit_price: None,
            stop_price: None,
            trail_amount: None,
            trail_percent: None,
            quantity: 10.0,
            parent_order_id: None,
            spread_price: false,
            reduce_only: false,
            post_only: false,
        }
    }

    fn ctx(origin: &Origin) -> Context<'_> {
        Context { origin, strategy: false, grouped: false, block: false }
    }

    #[test]
    fn only_a_plain_api_market_or_limit_order_may_carry_an_algo() {
        let api = Origin::Api;
        assert!(refuse_unsupported(&ctx(&api), &cmd(OrderType::Market)).is_ok());
        assert!(refuse_unsupported(&ctx(&api), &cmd(OrderType::Limit)).is_ok());
        for t in [OrderType::Stop, OrderType::StopLimit, OrderType::TrailingStop] {
            assert!(refuse_unsupported(&ctx(&api), &cmd(t)).is_err());
        }
        let mut stopped = cmd(OrderType::Market);
        stopped.stop_price = Some(1.0);
        assert!(refuse_unsupported(&ctx(&api), &stopped).is_err());
        let fix = Origin::Fix { cl_ord_id: "x".into() };
        assert!(refuse_unsupported(&ctx(&fix), &cmd(OrderType::Market)).is_err());
        assert!(refuse_unsupported(&ctx(&Origin::Flatten), &cmd(OrderType::Market)).is_err());
        let by = |strategy, grouped, block| Context { origin: &api, strategy, grouped, block };
        for c in [by(true, false, false), by(false, true, false), by(false, false, true)] {
            assert_eq!(refuse_unsupported(&c, &cmd(OrderType::Market)).unwrap_err().status, StatusCode::UNPROCESSABLE_ENTITY);
        }
    }

    fn nyse() -> VenueCalendar {
        VenueCalendar {
            tz: chrono_tz::America::New_York,
            open: NaiveTime::from_hms_opt(9, 30, 0),
            close: NaiveTime::from_hms_opt(16, 0, 0),
            holidays: Default::default(),
            closed: false,
        }
    }

    #[test]
    fn session_start_is_the_open_of_the_session_or_the_next_one() {
        let at = |d, h, m| Utc.with_ymd_and_hms(2026, 12, d, h, m, 0).unwrap();
        // Tuesday 10:00 New York (15:00 UTC) is inside the session that opened at 14:30 UTC.
        assert_eq!(session_start(&nyse(), at(8, 15, 0)), at(8, 14, 30));
        // Tuesday 22:00 UTC is after the close: the next open is Wednesday.
        assert_eq!(session_start(&nyse(), at(8, 22, 0)), at(9, 14, 30));
        // Saturday: the next open is Monday.
        assert_eq!(session_start(&nyse(), at(12, 12, 0)), at(14, 14, 30));
        // A 24/7 venue starts at UTC midnight.
        assert_eq!(session_start(&always_open(), at(8, 15, 0)), at(8, 0, 0));
    }

    // The DB tests below place real parents on a throwaway Postgres.

    use crate::auth::AuthContext;
    use crate::handlers::SubmitOrderRequest;
    use crate::order_entry::tests::{event_types, set_threshold, stop_request, synthetic_world, CountingVenue};
    use crate::order_entry::submit;
    use crate::app_state::AppState;
    use std::sync::atomic::Ordering::SeqCst;
    use std::sync::Arc;
    use uuid::Uuid;

    const IGNORE: &str = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL";

    struct W {
        state: AppState,
        me: AuthContext,
        pf: Uuid,
        inst: i64,
        venue: Arc<CountingVenue>,
    }

    /// A trader, a portfolio, a listing with a mark of 99 / 101 (mid 100), and no calendars (24/7).
    async fn world(suffix: &str) -> W {
        let (state, me, pf, inst, venue) = synthetic_world(suffix).await;
        state.calendars().set_for_test(Default::default());
        state.marks().set_at(inst, 99.0, 101.0, Utc::now());
        W { state, me, pf, inst, venue }
    }

    fn end_in(minutes: i64) -> String {
        (Utc::now() + Duration::minutes(minutes)).to_rfc3339()
    }

    /// A market buy of `qty` with a twap over the next hour. `extra` overrides any field.
    fn parent(w: &W, qty: f64, extra: serde_json::Value) -> SubmitOrderRequest {
        let mut body = serde_json::json!({
            "side": "buy", "order_type": "market", "stop_price": null, "quantity": qty,
            "algo": { "kind": "twap", "end_at": end_in(60) },
        });
        body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        stop_request(w.pf, w.inst, body)
    }

    /// A plain limit buy of `qty` at 100.
    fn limit_buy(w: &W, qty: f64) -> SubmitOrderRequest {
        stop_request(w.pf, w.inst, serde_json::json!({ "side": "buy", "order_type": "limit", "limit_price": 100.0, "stop_price": null, "quantity": qty }))
    }

    async fn order_row(w: &W, id: &str) -> (String, bool, Option<String>, String) {
        sqlx::query_as("SELECT status, synthetic, external_order_id, time_in_force FROM order_state WHERE order_id = $1::uuid")
            .bind(id).fetch_one(w.state.pool()).await.unwrap()
    }

    /// Orders and algo rows with this id: both are 0 for a refused request.
    async fn rows(w: &W, id: &str) -> (i64, i64) {
        let orders = sqlx::query_scalar("SELECT count(*) FROM order_state WHERE order_id = $1::uuid").bind(id).fetch_one(w.state.pool()).await.unwrap();
        let algos = sqlx::query_scalar("SELECT count(*) FROM algo_order WHERE order_id = $1::uuid").bind(id).fetch_one(w.state.pool()).await.unwrap();
        (orders, algos)
    }

    async fn refused(w: &W, req: SubmitOrderRequest) -> String {
        let id = req.order_id.clone();
        let e = submit(&w.state, &w.me, req, Origin::Api).await.unwrap_err();
        assert_eq!(e.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", e.message);
        assert_eq!(rows(w, &id).await, (0, 0), "a refused algo writes nothing");
        e.message
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_twap_parent_is_stored_armed_with_its_algo_row() {
        let _ = IGNORE;
        let w = world("AL1").await;
        let req = parent(&w, 10.0, serde_json::json!({ "time_in_force": "day" }));
        let id = req.order_id.clone();
        submit(&w.state, &w.me, req, Origin::Api).await.unwrap();
        assert_eq!(order_row(&w, &id).await, ("armed".into(), false, None, "gtc".into()));
        assert_eq!(event_types(w.state.pool(), &id).await, ["order_submitted", "algo_started"]);
        assert_eq!(w.venue.0.load(SeqCst), 0, "the parent never goes to a venue");
        let algo = crate::algos::store::load(&mut *w.state.pool().acquire().await.unwrap(), id.parse().unwrap()).await.unwrap().unwrap();
        assert_eq!((algo.kind, algo.arrival_px, algo.state), (Kind::Twap, 100.0, State::Running));
        assert_eq!((algo.slice_secs, algo.complete_at_end, algo.price_cap, algo.curve_source), (60, false, None, None));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn the_arrival_price_is_the_last_price_when_the_mark_has_one_side() {
        let w = world("AL2").await;
        w.state.marks().set(w.inst, 0.0, 0.0, Some(97.5), "TEST", false);
        let req = parent(&w, 10.0, serde_json::json!({}));
        let id = req.order_id.clone();
        submit(&w.state, &w.me, req, Origin::Api).await.unwrap();
        let px: f64 = sqlx::query_scalar("SELECT arrival_px FROM algo_order WHERE order_id = $1::uuid").bind(&id).fetch_one(w.state.pool()).await.unwrap();
        assert_eq!(px, 97.5);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_limit_parent_stores_the_cap() {
        let w = world("AL3").await;
        let req = parent(&w, 10.0, serde_json::json!({ "order_type": "limit", "limit_price": 102.5, "algo": { "kind": "vwap", "end_at": end_in(120) } }));
        let id = req.order_id.clone();
        submit(&w.state, &w.me, req, Origin::Api).await.unwrap();
        let algo = crate::algos::store::load(&mut *w.state.pool().acquire().await.unwrap(), id.parse().unwrap()).await.unwrap().unwrap();
        assert_eq!((algo.kind, algo.price_cap, algo.curve_source.as_deref()), (Kind::Vwap, Some(102.5), Some("default")));
        assert_eq!(order_row(&w, &id).await.0, "armed");
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn pov_is_stored_with_its_participation_when_the_listing_has_volume() {
        let w = world("AL4").await;
        let bar = gateway::md::bars::Bar {
            open_time: Utc::now() - Duration::minutes(5),
            open: 1.0, high: 1.0, low: 1.0, close: 1.0, volume: Some(10.0),
            origin: gateway::md::bars::BarOrigin::Built, product: "TEST".into(),
        };
        crate::bar_store::upsert(w.state.pool(), w.inst, gateway::md::bars::BarTier::M1, &[bar]).await.unwrap();
        let req = parent(&w, 10.0, serde_json::json!({ "algo": { "kind": "pov", "participation": 0.1, "end_at": end_in(60) } }));
        let id = req.order_id.clone();
        submit(&w.state, &w.me, req, Origin::Api).await.unwrap();
        let part: Option<f64> = sqlx::query_scalar("SELECT participation FROM algo_order WHERE order_id = $1::uuid").bind(&id).fetch_one(w.state.pool()).await.unwrap();
        assert_eq!(part, Some(0.1));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn pov_refused_without_volume() {
        let w = world("AL5").await;
        let message = refused(&w, parent(&w, 10.0, serde_json::json!({ "algo": { "kind": "pov", "participation": 0.1, "end_at": end_in(60) } }))).await;
        assert_eq!(message, "no volume data for this instrument");
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn algo_refused_without_a_mark() {
        let w = world("AL6").await;
        // A listing the mark store has never seen.
        w.state.marks().retain(|id, _| id != w.inst);
        let message = refused(&w, parent(&w, 10.0, serde_json::json!({}))).await;
        assert_eq!(message, "no fresh price to measure slippage against");
        // A mark with no price at all.
        w.state.marks().set(w.inst, 0.0, 0.0, None, "TEST", false);
        let message = refused(&w, parent(&w, 10.0, serde_json::json!({ "order_type": "limit", "limit_price": 100.0 }))).await;
        assert_eq!(message, "no fresh price to measure slippage against");
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn window_rules_are_enforced() {
        let w = world("AL7").await;
        let algo = |v: serde_json::Value| parent(&w, 10.0, serde_json::json!({ "algo": v }));
        // an end in the past
        refused(&w, algo(serde_json::json!({ "kind": "twap", "end_at": end_in(-5) }))).await;
        // more than 24 hours
        refused(&w, algo(serde_json::json!({ "kind": "twap", "end_at": end_in(25 * 60) }))).await;
        // one slice only: a window of 60 s with slices of 60 s
        refused(&w, algo(serde_json::json!({ "kind": "twap", "end_at": end_in(1), "slice_secs": 60 }))).await;
        // a slice below the minimum
        refused(&w, algo(serde_json::json!({ "kind": "twap", "end_at": end_in(60), "slice_secs": 5 }))).await;
        // an end before the start
        refused(&w, algo(serde_json::json!({ "kind": "twap", "start_at": end_in(90), "end_at": end_in(60) }))).await;
        // participation on a twap, no participation on a pov, an unknown kind
        refused(&w, algo(serde_json::json!({ "kind": "twap", "end_at": end_in(60), "participation": 0.1 }))).await;
        refused(&w, algo(serde_json::json!({ "kind": "pov", "end_at": end_in(60) }))).await;
        refused(&w, algo(serde_json::json!({ "kind": "iceberg", "end_at": end_in(60) }))).await;
        // an equity VWAP window that runs past one session
        let cal = VenueCalendar {
            tz: chrono_tz::America::New_York,
            open: NaiveTime::from_hms_opt(9, 30, 0),
            close: NaiveTime::from_hms_opt(16, 0, 0),
            holidays: Default::default(),
            closed: false,
        };
        // Start at the next session's open, so the window runs past that
        // session's close on any day of the week.
        let start = session_start(&cal, Utc::now()).max(Utc::now()) + Duration::minutes(1);
        let end = start + Duration::hours(23);
        let venue: String = sqlx::query_scalar("SELECT venue FROM instrument WHERE id = $1").bind(w.inst).fetch_one(w.state.pool()).await.unwrap();
        w.state.calendars().set_for_test(std::collections::HashMap::from([(venue, cal)]));
        let message = refused(
            &w,
            algo(serde_json::json!({ "kind": "vwap", "start_at": start.to_rfc3339(), "end_at": end.to_rfc3339() })),
        )
        .await;
        assert_eq!(message, "vwap window must end inside one session");
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn algo_refused_for_stop_and_contingent_orders() {
        let w = world("AL8").await;
        let algo = serde_json::json!({ "kind": "twap", "end_at": end_in(60) });
        for extra in [
            serde_json::json!({ "order_type": "stop", "stop_price": 100.0 }),
            serde_json::json!({ "order_type": "stop_limit", "stop_price": 100.0, "limit_price": 99.0 }),
            serde_json::json!({ "order_type": "trailing_stop", "trail_amount": 1.0 }),
            serde_json::json!({ "stop_price": 100.0 }),
            serde_json::json!({ "contingency": { "kind": "bracket", "take_profit": 110.0, "stop_loss": 90.0 } }),
        ] {
            let mut body = extra.as_object().unwrap().clone();
            body.insert("algo".into(), algo.clone());
            refused(&w, parent(&w, 10.0, serde_json::Value::Object(body))).await;
        }
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn algo_refused_with_an_allocation_plan() {
        let w = world("AL9").await;
        let other = crate::groups_api::tests::portfolio(w.state.pool()).await;
        let plan = serde_json::json!({ "mode": "percent", "legs": [{ "portfolio_id": other, "weight": 100.0 }] });
        let message = refused(&w, parent(&w, 10.0, serde_json::json!({ "allocation": plan }))).await;
        assert!(message.contains("block"), "{message}");
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn algo_refused_from_fix_and_strategy_origins() {
        let w = world("AL10").await;
        for origin in [Origin::Fix { cl_ord_id: "x".into() }, Origin::Flatten] {
            let req = parent(&w, 10.0, serde_json::json!({}));
            let id = req.order_id.clone();
            let e = submit(&w.state, &w.me, req, origin).await.unwrap_err();
            assert_eq!(e.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", e.message);
            assert_eq!(rows(&w, &id).await, (0, 0));
        }
        // An order on the portfolio of a strategy.
        let pool = w.state.pool().clone();
        let code = crate::strategies::test_support::seed_strategy(&pool).await;
        let (pf, service): (Uuid, Uuid) = sqlx::query_as("SELECT portfolio_id, principal_id FROM strategy WHERE code = $1")
            .bind(&code).fetch_one(&pool).await.unwrap();
        let account = crate::strategies::test_support::seed_account(&pool, pf).await;
        let conn: String = sqlx::query_scalar("SELECT broker_connection_code FROM account WHERE id = $1").bind(account).fetch_one(&pool).await.unwrap();
        let inst = crate::order_entry::tests::g_instrument(&pool, "AL10S").await;
        sqlx::query("INSERT INTO broker_instrument (instrument_id, broker_code, broker_symbol, is_tradeable) VALUES ($1, $2, 'ALSYM', true)")
            .bind(inst).bind(&conn).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO strategy_connection (strategy_code, broker_code, account_id) VALUES ($1, $2, $3)")
            .bind(&code).bind(&conn).bind(account).execute(&pool).await.unwrap();
        w.state.strategies().reload(&pool).await.unwrap();
        let mut req = crate::order_entry::tests::request(pf, "ALSYM", &conn);
        req.algo = Some(serde_json::from_value(serde_json::json!({ "kind": "twap", "end_at": end_in(60) })).unwrap());
        let id = req.order_id.clone();
        let auth = AuthContext::machine(service, "svc".into());
        let e = submit(&w.state, &auth, req, Origin::Api).await.unwrap_err();
        assert_eq!(e.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", e.message);
        assert!(e.message.contains("strategy"), "{}", e.message);
        assert_eq!(rows(&w, &id).await, (0, 0));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn parent_gated_for_full_quantity() {
        let w = world("AL11").await;
        // One slice of a 10-lot would pass a limit of 5; the whole order does not.
        sqlx::query("INSERT INTO risk_limits (portfolio_id, instrument_id, max_order_quantity) VALUES ($1, $2, 5)")
            .bind(w.pf).bind(w.inst.to_string()).execute(w.state.pool()).await.unwrap();
        let req = parent(&w, 10.0, serde_json::json!({}));
        let id = req.order_id.clone();
        let e = submit(&w.state, &w.me, req, Origin::Api).await.unwrap_err();
        assert_eq!(e.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", e.message);
        // The refusal is on record, as for any order. No algo row.
        let status: String = sqlx::query_scalar("SELECT status FROM order_state WHERE order_id = $1::uuid").bind(&id).fetch_one(w.state.pool()).await.unwrap();
        assert_eq!((status.as_str(), rows(&w, &id).await.1), ("rejected", 0));
        let ok = parent(&w, 5.0, serde_json::json!({}));
        submit(&w.state, &w.me, ok, Origin::Api).await.unwrap();
    }

    /// The exposure rule for Task 5: the parent counts with its leaves, its children do not count again.
    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn the_parent_counts_in_full_and_its_children_are_not_counted_twice() {
        let w = world("AL12").await;
        sqlx::query("INSERT INTO risk_limits (portfolio_id, instrument_id, max_position_quantity) VALUES ($1, $2, 12)")
            .bind(w.pf).bind(w.inst.to_string()).execute(w.state.pool()).await.unwrap();
        let req = parent(&w, 10.0, serde_json::json!({}));
        let id = req.order_id.clone();
        submit(&w.state, &w.me, req, Origin::Api).await.unwrap();
        // A child of 4 is working. It is inside the 10 of the parent.
        let child = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO order_state (order_id, client_order_id, principal_id, portfolio_id, account_id, broker_connection_code, \
                instrument_id, side, order_type, time_in_force, limit_price, original_qty, leaves_qty, cum_qty, status, version, origin, \
                parent_order_id, contingency) \
             SELECT $2, 'child', principal_id, portfolio_id, account_id, broker_connection_code, instrument_id, side, 'limit', 'gtc', 100, 4, 4, 0, \
                'routed', 0, 'API', order_id, 'algo' FROM order_state WHERE order_id = $1::uuid",
        )
        .bind(&id).bind(child).execute(w.state.pool()).await.unwrap();
        // 10 (parent) + 3 > 12: another order cannot squeeze past the parent.
        let e = submit(&w.state, &w.me, limit_buy(&w, 3.0), Origin::Api).await.unwrap_err();
        assert_eq!(e.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", e.message);
        assert!(e.message.contains("position"), "{}", e.message);
        // 10 + 2 = 12 passes. With the child counted again it would be 16.
        submit(&w.state, &w.me, limit_buy(&w, 2.0), Origin::Api).await.unwrap();
        sqlx::query("DELETE FROM order_state WHERE order_id = $1").bind(child).execute(w.state.pool()).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_parent_over_the_approval_threshold_is_held_with_a_pending_algo() {
        let w = world("AL13").await;
        set_threshold(w.state.pool(), w.pf, 50.0).await;
        let req = parent(&w, 10.0, serde_json::json!({}));
        let id = req.order_id.clone();
        submit(&w.state, &w.me, req, Origin::Api).await.unwrap();
        assert_eq!(order_row(&w, &id).await.0, "pending_approval");
        let algo = crate::algos::store::load(&mut *w.state.pool().acquire().await.unwrap(), id.parse().unwrap()).await.unwrap().unwrap();
        assert_eq!(algo.state, State::PendingApproval);
        assert_eq!(event_types(w.state.pool(), &id).await, ["order_submitted", "compliance_checked", "approval_requested"]);
    }

    // The `armed` audit: an armed algo parent (synthetic = false) is not a stop. Each path below must leave it alone.

    /// A working child of the parent, as a row.
    async fn add_child(w: &W, parent: &str, filled: f64) -> Uuid {
        let child = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO order_state (order_id, client_order_id, principal_id, portfolio_id, account_id, broker_connection_code, \
                instrument_id, side, order_type, time_in_force, limit_price, original_qty, leaves_qty, cum_qty, status, version, origin, \
                parent_order_id, contingency) \
             SELECT $2, 'child', principal_id, portfolio_id, account_id, broker_connection_code, instrument_id, side, 'limit', 'gtc', 100, 4, 4 - $3, $3, \
                'routed', 0, 'API', order_id, 'algo' FROM order_state WHERE order_id = $1::uuid",
        )
        .bind(parent).bind(child).bind(filled).execute(w.state.pool()).await.unwrap();
        child
    }

    async fn placed(w: &W) -> String {
        let req = parent(w, 10.0, serde_json::json!({}));
        let id = req.order_id.clone();
        submit(&w.state, &w.me, req, Origin::Api).await.unwrap();
        id
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn an_armed_algo_parent_is_not_fired_as_a_stop() {
        let w = world("AL20").await;
        let id = placed(&w).await;
        let before = event_types(w.state.pool(), &id).await;
        // A mark that would fire any stop near it.
        w.state.marks().set_at(w.inst, 1.0, 2.0, Utc::now());
        crate::stop_watch::pass(&w.state, Utc::now()).await.unwrap();
        // Even a direct trigger does nothing.
        let outcome = crate::order_entry::trigger_stop(&w.state, id.parse().unwrap(), 1.0).await.unwrap();
        assert_eq!(outcome, crate::order_entry::TriggerOutcome::AlreadyDone);
        assert_eq!(order_row(&w, &id).await.0, "armed");
        assert_eq!(event_types(w.state.pool(), &id).await, before);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn the_contingency_paths_ignore_an_algo_parent_and_its_children() {
        let w = world("AL21").await;
        let id = placed(&w).await;
        let child = add_child(&w, &id, 1.0).await;
        let before = event_types(w.state.pool(), &id).await;
        crate::contingency::sweep(&w.state).await;
        // Booking a fill on the child: no sibling is cancelled, the parent is not touched.
        let mut tx = w.state.pool().begin().await.unwrap();
        crate::contingency::lock_group(&mut tx, child).await.unwrap();
        let row = sqlx::query(&format!("SELECT {} FROM order_state WHERE order_id = $1", crate::order_entry::STATE_COLUMNS))
            .bind(child).fetch_one(&mut *tx).await.unwrap();
        let child_state = crate::order_entry::state_from_row(&row).unwrap();
        crate::contingency::on_booked(&mut tx, &child_state, true).await.unwrap();
        let row = sqlx::query(&format!("SELECT {} FROM order_state WHERE order_id = $1::uuid", crate::order_entry::STATE_COLUMNS))
            .bind(&id).fetch_one(&mut *tx).await.unwrap();
        let parent_state = crate::order_entry::state_from_row(&row).unwrap();
        crate::contingency::on_booked(&mut tx, &parent_state, true).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(order_row(&w, &id).await.0, "armed");
        assert_eq!(event_types(w.state.pool(), &id).await, before);
        let child_status: String = sqlx::query_scalar("SELECT status FROM order_state WHERE order_id = $1").bind(child).fetch_one(w.state.pool()).await.unwrap();
        assert_eq!(child_status, "routed");
        sqlx::query("DELETE FROM order_state WHERE order_id = $1").bind(child).execute(w.state.pool()).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn kill_ends_an_armed_algo_parent_locally() {
        let w = world("AL22").await;
        let (killed, canceled) = (placed(&w).await, placed(&w).await);
        let actor = crate::risk_kill::Actor { principal_id: w.me.principal_id, is_admin: false };
        let report = crate::risk_kill::kill(&w.state, &actor, crate::risk_kill::KillScope::Own, false).await.unwrap();
        assert!(report.cancel_failures.is_empty(), "{:?}", report.cancel_failures);
        // Both parents are mine: the kill cancels both, with no venue call.
        for id in [&killed, &canceled] {
            assert_eq!(order_row(&w, id).await.0, "canceled");
            let state: String = sqlx::query_scalar("SELECT state FROM algo_order WHERE order_id = $1::uuid").bind(id).fetch_one(w.state.pool()).await.unwrap();
            assert_eq!(state, "canceled");
        }
        assert_eq!(w.venue.0.load(SeqCst), 0);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn cancel_ends_an_armed_algo_parent_locally() {
        let w = world("AL23").await;
        let id = placed(&w).await;
        let outcome = crate::order_entry::cancel_checked(&w.state, &w.me, id.parse().unwrap(), None).await.unwrap();
        assert!(matches!(outcome, crate::order_entry::CancelOutcome::Canceled));
        assert_eq!(order_row(&w, &id).await.0, "canceled");
        assert_eq!(w.venue.0.load(SeqCst), 0);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_stale_mark_is_no_arrival_price_and_a_fresh_one_is_stored_with_its_time() {
        let w = world("AL30").await;
        w.state.marks().set_at(w.inst, 99.0, 101.0, Utc::now() - Duration::minutes(5));
        let message = refused(&w, parent(&w, 10.0, serde_json::json!({}))).await;
        assert_eq!(message, "no fresh price to measure slippage against");
        // a stale last-only mark too
        let stale = Utc::now() - Duration::minutes(5);
        w.state.marks().set_at(w.inst, 0.0, 0.0, stale);
        refused(&w, parent(&w, 10.0, serde_json::json!({}))).await;
        let ts = DateTime::from_timestamp_micros((Utc::now() - Duration::seconds(5)).timestamp_micros()).unwrap();
        w.state.marks().set_at(w.inst, 99.0, 101.0, ts);
        let req = parent(&w, 10.0, serde_json::json!({}));
        let id = req.order_id.clone();
        submit(&w.state, &w.me, req, Origin::Api).await.unwrap();
        let (px, at): (f64, DateTime<Utc>) = sqlx::query_as("SELECT arrival_px, arrival_at FROM algo_order WHERE order_id = $1::uuid").bind(&id).fetch_one(w.state.pool()).await.unwrap();
        assert_eq!((px, at), (100.0, ts));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn algo_refused_on_a_spread_instrument() {
        let w = world("AL31").await;
        let pool = w.state.pool().clone();
        let (near, far) = (crate::order_entry::tests::g_instrument(&pool, "AL31N").await, crate::order_entry::tests::g_instrument(&pool, "AL31F").await);
        sqlx::query("INSERT INTO future_spread (instrument_id, near_id, far_id) VALUES ($1, $2, $3)").bind(w.inst).bind(near).bind(far).execute(&pool).await.unwrap();
        let message = refused(&w, parent(&w, 10.0, serde_json::json!({}))).await;
        sqlx::query("DELETE FROM future_spread WHERE instrument_id = $1").bind(w.inst).execute(&pool).await.unwrap();
        assert!(message.contains("spread"), "{message}");
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_child_counts_again_once_its_parent_has_ended() {
        let w = world("AL32").await;
        sqlx::query("INSERT INTO risk_limits (portfolio_id, instrument_id, max_position_quantity) VALUES ($1, $2, 12)")
            .bind(w.pf).bind(w.inst.to_string()).execute(w.state.pool()).await.unwrap();
        let id = placed(&w).await;
        let child = add_child(&w, &id, 0.0).await;
        // at a venue: the parent's cancel leaves it working
        sqlx::query("UPDATE order_state SET external_order_id = 'v-child' WHERE order_id = $1").bind(child).execute(w.state.pool()).await.unwrap();
        // parent canceled, child still working: 4 + 9 > 12, 4 + 8 = 12
        crate::order_entry::cancel_checked(&w.state, &w.me, id.parse().unwrap(), None).await.unwrap();
        let e = submit(&w.state, &w.me, limit_buy(&w, 9.0), Origin::Api).await.unwrap_err();
        assert!(e.message.contains("position"), "{}", e.message);
        submit(&w.state, &w.me, limit_buy(&w, 8.0), Origin::Api).await.unwrap();
        sqlx::query("DELETE FROM order_state WHERE order_id = $1").bind(child).execute(w.state.pool()).await.unwrap();
    }
}
