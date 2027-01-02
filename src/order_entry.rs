//! The one order path. REST (`handlers::orders_submit`, `orders_cancel`),
//! the FIX acceptor for strategies, and Flatten all submit and cancel here.
//! Every order gets the same checks and is booked the same way.

use axum::http::StatusCode;
use chrono::Utc;
use sqlx::{query_scalar, Row};
use tracing::{error, info, warn};
use uuid::Uuid;

use dataprovider::OptionKind;
use gateway::adapter::{BrokerError, BrokerOrderRequest};
use gateway::md::contracts::ContractKindTag;
use gateway::routing::ContractRef;

use crate::alerts;
use crate::app_state::AppState;
use crate::auth::AuthContext;
use crate::domain::orders::aggregate::{EventMetadata, OrderAggregate};
use crate::domain::orders::commands::{ArmOrder, CancelOrder, HoldForApproval, ExecutionReport, OrderCommand, ReceiveExecutionReport, RouteOrder, StartAlgo, SubmitOrder, TriggerStop};
use crate::domain::orders::events::{OrderDomainEvent, OrderEventPayload, OrderEventType};
use crate::domain::orders::state::{OrderAggregateState, OrderStatus, OrderType, TimeInForce};
use crate::event_bus::publish_appended;
use crate::event_store::{NewOrderEvent, OrderEventStore};
use crate::handlers::{
    actor_for, domain_event_to_new_event, map_rejection_to_api_error, parse_order_side, parse_order_status,
    parse_order_type, parse_time_in_force, require_order_grant, resolve_instrument_ref, ApiError, OrderAccess,
    SubmitOrderRequest,
};
use crate::domain::orders::risk::RiskRejection;
use crate::risk_engine::{PgRiskDataProvider, RiskCheckError, RiskEngine};
use crate::strategies::{self, guard, Strategy};

/// Where an order came from. Recorded on the order (`order_state.origin`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    Api,
    Fix { cl_ord_id: String },
    Flatten,
    /// An order the OMS did not place, adopted from a venue report.
    /// It is a manual or third-party order.
    External,
}

impl Origin {
    pub fn as_str(&self) -> &'static str {
        match self {
            Origin::Api => "API",
            Origin::Fix { .. } => "FIX",
            Origin::Flatten => "FLATTEN",
            Origin::External => "EXTERNAL",
        }
    }
}

/// A pre-trade rejection as the API reports it; the reason names the check.
pub(crate) fn risk_api_error(order_id: Uuid, rejection: RiskRejection) -> ApiError {
    warn!(order_id = %order_id, code = %rejection.code, message = %rejection.message, "order rejected by pre-trade risk");
    ApiError {
        status: StatusCode::UNPROCESSABLE_ENTITY,
        message: format!("risk check failed [{}]: {}", rejection.code, rejection.message),
    }
}

/// For a strategy order that names its instrument by broker symbol and broker code.
/// Returns (the strategy's account for that broker, the instrument id).
/// Returns `None` when the order names its instrument another way.
async fn strategy_route(pool: &sqlx::PgPool, strategy: &Strategy, req: &SubmitOrderRequest) -> Result<Option<(Uuid, i64)>, ApiError> {
    let (None, Some(symbol), Some(venue)) = (&req.instrument_id, &req.symbol, &req.venue) else {
        return Ok(None);
    };
    let unprocessable = |message: String| ApiError { status: StatusCode::UNPROCESSABLE_ENTITY, message };
    let account = *strategy
        .connections
        .get(venue)
        .ok_or_else(|| unprocessable(format!("strategy has no connection for {venue}")))?;
    let instrument_id: i64 = query_scalar(
        "SELECT instrument_id FROM broker_instrument WHERE broker_symbol = $1 AND broker_code = $2 AND is_tradeable = true",
    )
    .bind(symbol)
    .bind(venue)
    .fetch_optional(pool)
    .await
    .map_err(|err| ApiError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: format!("failed to resolve broker symbol: {:?}", err),
    })?
    .ok_or_else(|| unprocessable(format!("{symbol} is not tradeable on {venue}")))?;
    Ok(Some((account, instrument_id)))
}

/// One granted venue for an instrument: the ACTIVE account of the portfolio on a granted connection,
/// and whether its broker routes the instrument.
pub(crate) struct GrantedVenue {
    pub account_id: Uuid,
    pub broker_code: String,
    pub connection_code: String,
    pub environment: Option<String>,
    pub connection_status: Option<String>,
    /// The broker's mapping row: `Some(is_tradeable)` when it has one.
    pub mapped_tradeable: Option<bool>,
    /// The broker could route the instrument's market (listed contracts only).
    pub can_route: bool,
}

/// Every ACTIVE account of the portfolio on the given granted connections,
/// with how its broker relates to the instrument.
pub(crate) async fn granted_venues(
    pool: &sqlx::PgPool,
    routes: &gateway::routing::ContractRoutes,
    portfolio_id: Uuid,
    instrument_id: i64,
    connections: &[String],
) -> Result<Vec<GrantedVenue>, ApiError> {
    // A listed contract has no row until a broker first routes it.
    // So a broker that can route its market counts as listing it.
    let contract = load_contract_ref(pool, instrument_id).await?;
    let rows: Vec<(Uuid, String, String, Option<String>, Option<String>, Option<bool>)> = sqlx::query_as(
        "SELECT a.id, bc.broker_code, bc.code, bc.environment, bc.status, \
                (SELECT bi.is_tradeable FROM broker_instrument bi \
                 WHERE bi.instrument_id = $3 AND bi.broker_code = bc.broker_code) \
         FROM account a JOIN broker_connection bc ON bc.code = a.broker_connection_code \
         WHERE a.portfolio_id = $1 AND a.status = 'ACTIVE' AND a.broker_connection_code = ANY($2) \
         ORDER BY bc.code",
    )
    .bind(portfolio_id)
    .bind(connections)
    .bind(instrument_id)
    .fetch_all(pool)
    .await
    .map_err(|e| crate::handlers::internal("failed to load granted accounts", e))?;
    Ok(rows
        .into_iter()
        .map(|(account_id, broker_code, connection_code, environment, connection_status, mapped_tradeable)| {
            let can_route = contract.as_ref().is_some_and(|c| routes.get(&broker_code).is_some_and(|r| r.trades(&c.market_venue, c.kind)));
            GrantedVenue { account_id, broker_code, connection_code, environment, connection_status, mapped_tradeable, can_route }
        })
        .collect())
}

/// The venues an order for the instrument may go to.
/// A broker that already routes the contract wins over one that only could.
/// A roll must stay with the venue that holds the position.
pub(crate) fn offered_venues(venues: &[GrantedVenue]) -> Vec<&GrantedVenue> {
    let mapped: Vec<&GrantedVenue> = venues.iter().filter(|v| v.mapped_tradeable.is_some()).collect();
    if !mapped.is_empty() {
        return mapped;
    }
    venues.iter().filter(|v| v.can_route).collect()
}

/// The account that routes a non-strategy order: the ACTIVE account that a venue grant maintains.
/// `account_portfolio_connection` allows one account per (portfolio, connection).
/// A grant adopts an existing account and keeps its code, so the code is not matched.
/// An explicit `account_id` must be one of the granted accounts.
/// Without one, the single offered venue is used. This is the same list the ticket shows.
pub(crate) async fn granted_account(
    pool: &sqlx::PgPool,
    routes: &gateway::routing::ContractRoutes,
    portfolio_id: Uuid,
    instrument_id: i64,
    explicit: Option<&str>,
    grants: &[crate::grants::Grant],
) -> Result<Uuid, ApiError> {
    let unprocessable = |m: &str| ApiError { status: StatusCode::UNPROCESSABLE_ENTITY, message: m.to_string() };
    let explicit = explicit
        .map(|a| Uuid::parse_str(a).map_err(|_| ApiError { status: StatusCode::BAD_REQUEST, message: "account_id must be a UUID".to_string() }))
        .transpose()?;
    let connections: Vec<String> = grants
        .iter()
        .map(|g| match g {
            crate::grants::Grant::Venue { connection, .. } => connection.clone(),
        })
        .collect();
    let venues = granted_venues(pool, routes, portfolio_id, instrument_id, &connections).await?;
    if let Some(id) = explicit {
        return venues.iter().any(|v| v.account_id == id).then_some(id).ok_or_else(|| unprocessable("venue not granted to this portfolio"));
    }
    match offered_venues(&venues)[..] {
        [] => Err(unprocessable("venue not granted to this portfolio")),
        [one] => Ok(one.account_id),
        _ => Err(unprocessable("choose a venue")),
    }
}

/// How long a broker gets to resolve its own id for a contract.
const ROUTE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Ensures the broker has a `broker_instrument` row for a listed contract.
/// If the row is missing, it asks the broker's contract routing for the broker's own id.
/// An instrument that is not a listed contract goes to the usual mapping check.
pub(crate) async fn ensure_route(state: &AppState, instrument_id: i64, broker_code: &str) -> Result<(), ApiError> {
    ensure_route_within(state, instrument_id, broker_code, ROUTE_TIMEOUT).await
}

async fn ensure_route_within(state: &AppState, instrument_id: i64, broker_code: &str, timeout: std::time::Duration) -> Result<(), ApiError> {
    let pool = state.pool();
    let internal = |e: sqlx::Error| crate::handlers::internal("failed to resolve contract route", e);

    // 1. Already routed: nothing to do.
    let has_row: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM broker_instrument WHERE instrument_id = $1 AND broker_code = $2)")
        .bind(instrument_id)
        .bind(broker_code)
        .fetch_one(pool)
        .await
        .map_err(internal)?;
    if has_row {
        return Ok(());
    }

    // 2. Not a listed contract: the usual mapping check will decide.
    let Some(contract) = load_contract_ref(pool, instrument_id).await? else {
        return Ok(());
    };

    // 3. The broker must be able to trade the market of this contract.
    let routing = state.contract_routes().get(broker_code).filter(|r| r.trades(&contract.market_venue, contract.kind));
    let Some(routing) = routing else {
        let label = market_label(pool, &contract).await?;
        return Err(ApiError {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            message: format!("{broker_code} cannot trade {label}"),
        });
    };

    // 4. Ask the broker for its own id. This is a remote call, so it has a deadline.
    let could_not_resolve = |why: String| ApiError {
        status: StatusCode::BAD_GATEWAY,
        message: format!("{broker_code} could not resolve {}: {why}", contract.canonical_symbol),
    };
    let route = match tokio::time::timeout(timeout, routing.route(&contract)).await {
        Ok(Ok(route)) => route,
        Ok(Err(why)) => return Err(could_not_resolve(why)),
        Err(_) => return Err(could_not_resolve("timed out".to_string())),
    };

    // 5. Store it. Two orders may resolve the same contract at once. The first row wins.
    let inserted = sqlx::query(
        "INSERT INTO broker_instrument (instrument_id, broker_code, broker_symbol, broker_exchange, native_id, is_tradeable) \
         VALUES ($1, $2, $3, $4, $5, true) ON CONFLICT (instrument_id, broker_code) DO NOTHING",
    )
    .bind(instrument_id)
    .bind(broker_code)
    .bind(&route.broker_symbol)
    .bind(&route.broker_exchange)
    .bind(&route.native_id)
    .execute(pool)
    .await;
    match inserted {
        Ok(_) => Ok(()),
        // The broker's symbol is already mapped to a different instrument.
        Err(e) if e.as_database_error().and_then(|d| d.code()).as_deref() == Some("23505") => Err(ApiError {
            status: StatusCode::CONFLICT,
            message: format!("{broker_code} already maps {} to another instrument", route.broker_symbol),
        }),
        Err(e) => Err(internal(e)),
    }
}

/// The instrument as a listed contract.
/// Returns `None` unless the instrument is an option or future with a derivative row.
async fn load_contract_ref(pool: &sqlx::PgPool, instrument_id: i64) -> Result<Option<ContractRef>, ApiError> {
    let refuse = |message: &str| ApiError { status: StatusCode::UNPROCESSABLE_ENTITY, message: message.to_string() };
    let row: Option<(String, String, String, Option<String>, Option<String>, Option<f64>, chrono::NaiveDate, f64)> = sqlx::query_as(
        "SELECT i.venue, i.instrument_class, i.symbol, \
                COALESCE(d.underlying_symbol, u.symbol), d.option_kind, d.strike_price::float8, \
                d.expiry_date, i.contract_size::float8 \
         FROM instrument i \
         JOIN instrument_derivative d ON d.instrument_id = i.id \
         LEFT JOIN instrument u ON u.id = d.underlying_id \
         WHERE i.id = $1 AND i.instrument_class IN ('OPTION', 'FUTURE') AND d.expiry_date IS NOT NULL",
    )
    .bind(instrument_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| crate::handlers::internal("failed to load contract", e))?;
    let Some((market_venue, class, canonical_symbol, underlying, option_kind, strike, expiry, multiplier)) = row else {
        return Ok(None);
    };
    let underlying_symbol = underlying.ok_or_else(|| refuse("contract has no underlying"))?;
    let (kind, right) = match (class.as_str(), option_kind.as_deref()) {
        ("OPTION", Some("CALL")) => (ContractKindTag::Options, Some(OptionKind::Call)),
        ("OPTION", Some("PUT")) => (ContractKindTag::Options, Some(OptionKind::Put)),
        ("OPTION", _) => return Err(refuse("option is neither a call nor a put")),
        _ => (ContractKindTag::Futures, None),
    };
    Ok(Some(ContractRef { market_venue, kind, canonical_symbol, underlying_symbol, expiry, right, strike, multiplier }))
}

/// The name of the contract's market for an error message: its listing label, else its venue code.
async fn market_label(pool: &sqlx::PgPool, contract: &ContractRef) -> Result<String, ApiError> {
    let wanted = match contract.kind {
        ContractKindTag::Options => crate::derivative_markets::MarketKind::Options,
        ContractKindTag::Futures => crate::derivative_markets::MarketKind::Futures,
    };
    let markets = crate::derivative_markets::load(pool)
        .await
        .map_err(|e| crate::handlers::internal("failed to load derivative markets", e))?;
    let found = markets.iter().find(|m| m.venue == contract.market_venue && m.kind == wanted);
    Ok(found.map_or_else(|| contract.market_venue.clone(), |m| m.label.clone()))
}

/// How an order links to others: a roll leg has a parent only; a bracket or OCO member also has a kind.
#[derive(Clone, Copy, Default)]
pub(crate) struct Link {
    pub parent: Option<Uuid>,
    pub contingency: Option<&'static str>,
    /// A bracket exit leg that waits for its entry.
    pub release_on_fill: bool,
    /// Held natively by the venue. A member sent with its group, not on its own.
    /// As a request: the caller allows it. The order keeps it only if the venue holds the group.
    pub native: bool,
    /// An algo parent: the OMS holds it and sends child orders. Set by `submit_inner`, not by the caller.
    pub algo: bool,
}

/// Insert an order's state row (status and quantities as `s` has them).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn insert_order_state(
    conn: &mut sqlx::PgConnection,
    order_id: Uuid,
    s: &OrderAggregateState,
    principal_id: Uuid,
    broker_connection_code: &str,
    origin: &Origin,
    fix_cl_ord_id: &Option<String>,
    link: Link,
) -> Result<(), ApiError> {
    sqlx::query(
        r#"
        INSERT INTO order_state (
            order_id,
            client_order_id,
            principal_id,
            portfolio_id,
            account_id,
            instrument_id,
            side,
            order_type,
            time_in_force,
            limit_price,
            stop_price,
            original_qty,
            leaves_qty,
            cum_qty,
            avg_px,
            status,
            resume_to_status,
            version,
            broker_connection_code,
            origin,
            fix_cl_ord_id,
            responsible_principal_id,
            parent_order_id,
            synthetic,
            trail_amount,
            trail_percent,
            trail_ref,
            armed_at,
            contingency,
            release_on_fill,
            native_group,
            reduce_only,
            post_only
        ) VALUES (
            $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21,
            -- a strategy's order answers to its responsible user; anyone else's to themselves
            COALESCE((SELECT owner_principal_id FROM strategy WHERE principal_id = $3 LIMIT 1), $3),
            $22, $23, $24, $25, $26, $27, $28, $29, $30, $31, $32
        )
        "#
    )
    .bind(order_id)
    .bind(&s.client_order_id)
    .bind(principal_id)
    .bind(Uuid::parse_str(&s.portfolio_id).unwrap())
    .bind(Uuid::parse_str(&s.account_id).unwrap())
    .bind(&s.instrument_id)
    .bind(s.side.as_str())
    .bind(s.order_type.as_str())
    .bind(s.time_in_force.as_str())
    .bind(s.limit_price)
    .bind(s.stop_price)
    .bind(s.original_qty)
    .bind(s.leaves_qty)
    .bind(s.cum_qty)
    .bind(s.avg_px)
    .bind(s.status.as_str())
    .bind(s.resume_to_status.map(|status| status.as_str()))
    .bind(s.version)
    .bind(broker_connection_code)
    .bind(origin.as_str())
    .bind(fix_cl_ord_id)
    .bind(link.parent)
    .bind(s.synthetic)
    .bind(s.trail_amount)
    .bind(s.trail_percent)
    .bind(s.trail_ref)
    .bind(s.armed_at)
    .bind(link.contingency)
    .bind(link.release_on_fill)
    .bind(link.native)
    .bind(s.reduce_only)
    .bind(s.post_only)
    .execute(&mut *conn)
    .await
    .map_err(|err| ApiError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: format!("failed to insert order state: {:?}", err),
    })?;
    Ok(())
}

/// Stores an order that the pre-trade checks refused.
/// One transaction stores it as submitted, then rejected with the check's reason.
/// The events publish after commit. The audit trail and the blotter show the order.
/// A FIX strategy learns of it from the queue.
#[allow(clippy::too_many_arguments)]
async fn record_rejection(
    state: &AppState,
    auth: &AuthContext,
    order_id: Uuid,
    cmd: SubmitOrder,
    broker_connection_code: &str,
    origin: &Origin,
    fix_cl_ord_id: &Option<String>,
    rejection: &RiskRejection,
) -> Result<(), ApiError> {
    let internal = |what: &str, err: String| ApiError { status: StatusCode::INTERNAL_SERVER_ERROR, message: format!("failed to {what}: {err}") };
    let (final_state, new_events) = rejected_order(auth, order_id, cmd, refusal_reason(rejection))?;
    let mut tx = state.pool().begin().await.map_err(|e| internal("start transaction", e.to_string()))?;
    insert_order_state(&mut tx, order_id, &final_state, auth.principal_id, broker_connection_code, origin, fix_cl_ord_id, Link::default()).await?;
    let appended = OrderEventStore::new(state.pool().clone())
        .append_events_in_tx(&mut tx, order_id, 0, &new_events)
        .await
        .map_err(|e| internal("append rejection events", format!("{e:?}")))?;
    tx.commit().await.map_err(|e| internal("commit rejection", e.to_string()))?;
    publish_appended(state.event_bus(), order_id, &new_events, &appended);
    Ok(())
}

/// An order that is submitted and at once rejected with `reason`.
/// Returns its final state and the two events. The caller stores them.
pub(crate) fn rejected_order(
    auth: &AuthContext,
    order_id: Uuid,
    cmd: SubmitOrder,
    reason: String,
) -> Result<(OrderAggregateState, Vec<NewOrderEvent>), ApiError> {
    let internal = |what: &str, err: String| ApiError { status: StatusCode::INTERNAL_SERVER_ERROR, message: format!("failed to {what}: {err}") };
    let mut aggregate = OrderAggregate::empty();
    let mut events = Vec::new();
    for command in [
        OrderCommand::SubmitOrder(cmd),
        OrderCommand::ReceiveExecutionReport(ReceiveExecutionReport {
            order_id: order_id.to_string(),
            report: ExecutionReport::Reject { reason, venue: None },
        }),
    ] {
        let metadata = EventMetadata { event_id: Uuid::new_v4().to_string(), timestamp: Utc::now(), actor: actor_for(auth), occurred_at: None };
        let decided = aggregate.decide(command, metadata).map_err(map_rejection_to_api_error)?;
        for event in &decided {
            aggregate.apply(event).map_err(|e| internal("apply rejection", format!("{e:?}")))?;
        }
        events.extend(decided);
    }
    let final_state = aggregate.state.clone().ok_or_else(|| internal("record rejection", "no state".into()))?;
    let new_events = events.iter().map(domain_event_to_new_event).collect::<Result<Vec<_>, _>>()?;
    Ok((final_state, new_events))
}

/// A new order as submitted: its state and its `order_submitted` event.
pub(crate) fn submitted_order(auth: &AuthContext, cmd: SubmitOrder) -> Result<(OrderAggregateState, Vec<NewOrderEvent>), ApiError> {
    submitted_checked(auth, cmd, Vec::new())
}

/// A `compliance_checked` event for an order that is already submitted in `applied`.
fn compliance_event(auth: &AuthContext, order_id: &str, version: i64, decision: String, rules: Vec<String>) -> OrderDomainEvent {
    OrderDomainEvent {
        event_id: Uuid::new_v4().to_string(),
        event_type: OrderEventType::ComplianceChecked,
        order_id: order_id.to_string(),
        timestamp: Utc::now(),
        actor: actor_for(auth),
        occurred_at: None,
        payload: OrderEventPayload::ComplianceChecked { decision, rules },
        version,
        status_after: OrderStatus::Submitted,
    }
}

/// `submitted_order`, and a `compliance_checked` event after the submit when rules applied.
pub(crate) fn submitted_checked(auth: &AuthContext, cmd: SubmitOrder, checked: Vec<String>) -> Result<(OrderAggregateState, Vec<NewOrderEvent>), ApiError> {
    let order_id = cmd.order_id.clone();
    let metadata = EventMetadata { event_id: Uuid::new_v4().to_string(), timestamp: Utc::now(), actor: actor_for(auth), occurred_at: None };
    let mut events = OrderAggregate::empty().decide(OrderCommand::SubmitOrder(cmd), metadata).map_err(map_rejection_to_api_error)?;
    let mut applied = OrderAggregate::empty();
    for event in &events {
        applied.apply(event).map_err(|e| crate::handlers::internal("failed to apply domain event", e))?;
    }
    if !checked.is_empty() {
        let version = applied.state.as_ref().map_or(1, |s| s.version + 1);
        let event = compliance_event(auth, &order_id, version, "pass".to_string(), checked);
        applied.apply(&event).map_err(|e| crate::handlers::internal("failed to apply domain event", e))?;
        events.push(event);
    }
    let state = applied.state.ok_or_else(|| crate::handlers::internal("missing aggregate state after submit", "no state"))?;
    let new_events = events.iter().map(domain_event_to_new_event).collect::<Result<Vec<_>, _>>()?;
    Ok((state, new_events))
}

/// What persisting a route found.
#[derive(Debug, PartialEq)]
pub enum RouteResult {
    Routed,
    /// The order closed first, by a fast fill or a cancel during routing.
    Terminal(OrderStatus),
    /// The order is already routed or is past `submitted`. Nothing to do.
    NotSubmitted,
}

/// Records that the venue took a `submitted` order under `external_order_id` (TX2).
/// It re-reads and retries on a concurrent update, because a fast fill can land first.
/// Order entry calls it after the broker call.
/// The order engine calls it for an `Ack` that recon found for a stuck order.
pub async fn persist_routed(
    pool: &sqlx::PgPool,
    bus: &crate::event_bus::EventBus,
    order_id: Uuid,
    venue: &str,
    external_order_id: &str,
    actor: &str,
) -> Result<RouteResult, ApiError> {
    persist_route(pool, bus, order_id, venue, external_order_id, true, actor).await
}

/// Records that a leg of a multi-leg order went to the venue with its parent.
/// The venue knows the parent as `parent_external_order_id`.
/// The leg's own row keeps no venue id. The venue has no order with that id for the leg,
/// and one venue order id belongs to one row.
pub async fn persist_leg_routed(
    pool: &sqlx::PgPool,
    bus: &crate::event_bus::EventBus,
    order_id: Uuid,
    venue: &str,
    parent_external_order_id: &str,
    actor: &str,
) -> Result<RouteResult, ApiError> {
    persist_route(pool, bus, order_id, venue, parent_external_order_id, false, actor).await
}

/// The columns `state_from_row` reads.
pub(crate) const STATE_COLUMNS: &str = "order_id, client_order_id, portfolio_id, account_id, instrument_id, \
     side, order_type, time_in_force, \
     limit_price::double precision AS limit_price, \
     stop_price::double precision AS stop_price, \
     synthetic, trail_amount::double precision AS trail_amount, \
     trail_percent::double precision AS trail_percent, \
     trail_ref::double precision AS trail_ref, armed_at, reduce_only, post_only, \
     original_qty::double precision AS original_qty, \
     leaves_qty::double precision AS leaves_qty, \
     cum_qty::double precision AS cum_qty, \
     avg_px::double precision AS avg_px, \
     status, resume_to_status, version, origin";

/// An order's aggregate state from its `order_state` row (`STATE_COLUMNS`).
pub(crate) fn state_from_row(row: &sqlx::postgres::PgRow) -> Result<OrderAggregateState, ApiError> {
    Ok(OrderAggregateState {
        order_id: row.get::<Uuid, _>("order_id").to_string(),
        client_order_id: row.get::<String, _>("client_order_id"),
        portfolio_id: row.get::<Uuid, _>("portfolio_id").to_string(),
        account_id: row.get::<Uuid, _>("account_id").to_string(),
        instrument_id: row.get::<String, _>("instrument_id"),
        side: parse_order_side(row.get::<String, _>("side"))?,
        order_type: parse_order_type(row.get::<String, _>("order_type"))?,
        time_in_force: parse_time_in_force(row.get::<String, _>("time_in_force"))?,
        limit_price: row.get::<Option<f64>, _>("limit_price"),
        stop_price: row.get::<Option<f64>, _>("stop_price"),
        original_qty: row.get::<f64, _>("original_qty"),
        leaves_qty: row.get::<f64, _>("leaves_qty"),
        cum_qty: row.get::<f64, _>("cum_qty"),
        avg_px: row.get::<Option<f64>, _>("avg_px"),
        status: parse_order_status(row.get::<String, _>("status"))?,
        resume_to_status: row.get::<Option<String>, _>("resume_to_status").map(parse_order_status).transpose()?,
        version: row.get::<i64, _>("version"),
        observed: row.get::<String, _>("origin") == "EXTERNAL",
        synthetic: row.get("synthetic"),
        trail_amount: row.get("trail_amount"),
        trail_percent: row.get("trail_percent"),
        trail_ref: row.get("trail_ref"),
        armed_at: row.get("armed_at"),
        reduce_only: row.get("reduce_only"),
        post_only: row.get("post_only"),
    })
}

async fn persist_route(
    pool: &sqlx::PgPool,
    bus: &crate::event_bus::EventBus,
    order_id: Uuid,
    venue: &str,
    external_order_id: &str,
    store_external: bool,
    actor: &str,
) -> Result<RouteResult, ApiError> {
    let event_store = OrderEventStore::new(pool.clone());
    const MAX_ROUTE_ATTEMPTS: u32 = 5;
    for attempt in 1..=MAX_ROUTE_ATTEMPTS {
        let row = sqlx::query(&format!("SELECT {STATE_COLUMNS} FROM order_state WHERE order_id = $1"))
        .bind(order_id)
        .fetch_one(pool)
        .await
        .map_err(|err| ApiError {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: format!("failed to re-read order state before routing: {:?}", err),
        })?;

        let current_state = state_from_row(&row)?;

        if current_state.status.is_terminal() {
            return Ok(RouteResult::Terminal(current_state.status));
        }
        if current_state.status != OrderStatus::Submitted {
            if !store_external {
                return Ok(RouteResult::NotSubmitted);
            }
            // A fill landed first (partially filled, not closed).
            // The venue id must still be on record. Otherwise nothing can cancel or reconcile the order.
            sqlx::query("UPDATE order_state SET external_order_id = $2 WHERE order_id = $1 AND external_order_id IS NULL")
                .bind(order_id)
                .bind(external_order_id)
                .execute(pool)
                .await
                .map_err(|err| ApiError {
                    status: StatusCode::INTERNAL_SERVER_ERROR,
                    message: format!("failed to record the venue's order id: {:?}", err),
                })?;
            return Ok(RouteResult::NotSubmitted);
        }

        let expected_version = current_state.version;
        let mut applied = OrderAggregate::from_state(current_state);

        let route_metadata = EventMetadata {
            event_id: Uuid::new_v4().to_string(),
            timestamp: Utc::now(),
            actor: actor.to_string(),
            occurred_at: None,
        };

        let attempt_events = applied
            .decide(
                OrderCommand::RouteOrder(RouteOrder {
                    order_id: order_id.to_string(),
                    venue: venue.to_string(),
                    external_order_id: external_order_id.to_string(),
                }),
                route_metadata,
            )
            .map_err(map_rejection_to_api_error)?;

        for event in &attempt_events {
            applied.apply(event).map_err(|err| ApiError {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: format!("failed to apply RouteOrder event: {:?}", err),
            })?;
        }

        let routed_state = applied.state.as_ref().ok_or(ApiError {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "missing aggregate state after routing".to_string(),
        })?;

        // If this fails, the venue holds the order while the OMS records it as submitted.
        // The stuck-order sweep of recon settles it.
        let mut tx2 = pool.begin().await.map_err(|err| ApiError {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: format!("failed to start TX2: {:?}", err),
        })?;

        sqlx::query(
            r#"
            UPDATE order_state
            SET status = $2, version = $3, external_order_id = $4, updated_at = $5
            WHERE order_id = $1 AND version = $6
            "#
        )
        .bind(order_id)
        .bind(routed_state.status.as_str())
        .bind(routed_state.version)
        .bind(store_external.then_some(external_order_id))
        .bind(Utc::now())
        .bind(expected_version)
        .execute(&mut *tx2)
        .await
        .map_err(|err| {
            error!(order_id = %order_id, error = ?err, "TX2: failed to update order_state to Routed");
            ApiError {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: format!("failed to update order_state after routing: {:?}", err),
            }
        })?;

        let mut route_new_events = Vec::with_capacity(attempt_events.len());
        for event in &attempt_events {
            route_new_events.push(domain_event_to_new_event(event)?);
        }

        let appended = match event_store
            .append_events_in_tx(&mut tx2, order_id, expected_version, &route_new_events)
            .await
        {
            Ok(r) => r,
            Err(crate::event_store::EventStoreError::Concurrency(c)) => {
                drop(tx2);
                if attempt == MAX_ROUTE_ATTEMPTS {
                    error!(order_id = %order_id, expected = c.expected, actual = c.actual, "TX2: exhausted retries appending OrderRouted event");
                    return Err(ApiError {
                        status: StatusCode::INTERNAL_SERVER_ERROR,
                        message: format!(
                            "failed to persist OrderRouted event: exhausted retries on a concurrent order update (expected {}, actual {})",
                            c.expected, c.actual
                        ),
                    });
                }
                warn!(order_id = %order_id, attempt, expected = c.expected, actual = c.actual, "TX2: order_state changed concurrently (likely a fast fill), retrying route persistence");
                tokio::time::sleep(std::time::Duration::from_millis(50 * attempt as u64)).await;
                continue;
            }
            Err(err) => {
                error!(order_id = %order_id, error = ?err, "TX2: failed to append OrderRouted event");
                return Err(ApiError {
                    status: StatusCode::INTERNAL_SERVER_ERROR,
                    message: format!("failed to persist OrderRouted event: {:?}", err),
                });
            }
        };

        tx2.commit().await.map_err(|err| {
            error!(order_id = %order_id, error = ?err, "TX2 commit failed — broker holds order but OMS status is Submitted");
            ApiError {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: format!("failed to commit routing transaction: {:?}", err),
            }
        })?;
        publish_appended(bus, order_id, &route_new_events, &appended);
        return Ok(RouteResult::Routed);
    }
    Ok(RouteResult::Routed)
}

/// What a failed broker call means for a stored order.
#[derive(Debug, PartialEq)]
pub enum RouteFailure {
    /// The venue refused the order. The OMS rejects it.
    Rejected(String),
    /// The order may or may not have reached the venue. Recon settles it.
    Unknown,
}

pub fn route_failure(err: &BrokerError) -> RouteFailure {
    match err {
        BrokerError::BrokerRejected(reason) => RouteFailure::Rejected(reason.clone()),
        _ => RouteFailure::Unknown,
    }
}

/// The connector's limit-rule exceptions. Takes the connector code
/// (`broker_connection.broker_code`, for example `IBKR_TWS`).
/// The connection code (`IBKR_TWS-PAPER`) names no connector.
pub(crate) fn venue_rules(broker_code: &str) -> risk::VenueRules {
    gateway::connectors::by_code(broker_code).map_or_else(risk::VenueRules::default, |c| risk::VenueRules {
        band_exempt: c.manifest().price_band_exempt,
        per_currency_notional: c.manifest().per_currency_notional,
    })
}

/// Books a definite reject of a stored order through the order engine.
pub(crate) async fn book_reject(state: &AppState, order_id: Uuid, reason: String) {
    state.engine().reject(order_id, reason, "oms").await;
}

/// What a cancel did: it asked the broker, which confirms on the execution stream,
/// or it canceled an order that never reached a broker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    Requested,
    Canceled,
}

/// An account's routing coordinates (its ACTIVE broker connection).
pub(crate) struct AccountRoute {
    pub broker_code: String,
    pub environment: String,
    pub broker_connection_code: String,
    pub external_account_ref: String,
}

/// Where orders of `account_id` go: its `broker_connection` (broker_code, environment) and the custodial ref.
/// Requires an ACTIVE connection.
pub(crate) async fn account_route(pool: &sqlx::PgPool, account_id: Uuid) -> Result<AccountRoute, ApiError> {
    let row = sqlx::query(
        "SELECT bc.broker_code, bc.environment, bc.code AS broker_connection_code, \
                a.external_account_ref \
         FROM account a \
         JOIN broker_connection bc ON bc.code = a.broker_connection_code \
         WHERE a.id = $1 AND bc.status = 'ACTIVE'"
    )
    .bind(account_id)
    .fetch_optional(pool)
    .await
    .map_err(|err| ApiError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: format!("failed to load account: {:?}", err),
    })?
    .ok_or_else(|| ApiError {
        status: StatusCode::BAD_REQUEST,
        message: "account not found or its broker connection is not active".to_string(),
    })?;
    Ok(AccountRoute {
        broker_code: row.get("broker_code"),
        environment: row.get("environment"),
        broker_connection_code: row.get("broker_connection_code"),
        external_account_ref: row.get("external_account_ref"),
    })
}

/// A connector refuses the instrument classes it cannot trade.
/// For example, the FIX IBKR connector has no futures path. An unknown connector is not blocked.
pub(crate) fn connector_trades(broker_code: &str, instrument_class: &str) -> Result<(), ApiError> {
    if let Some(c) = gateway::connectors::by_code(broker_code) {
        if !c.manifest().instrument_classes.contains(&instrument_class) {
            return Err(ApiError {
                status: StatusCode::UNPROCESSABLE_ENTITY,
                message: format!("{broker_code} cannot trade {instrument_class} instruments"),
            });
        }
    }
    Ok(())
}

/// How an order type reaches the market.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Placement {
    /// The venue holds the order itself.
    Native,
    /// The OMS holds the order and sends a market order when it triggers.
    Synthetic,
    /// No path can take the order.
    Refused,
}

/// Refuses a reduce-only or post-only order on a venue that does not take that flag.
pub(crate) fn venue_takes_flags(broker_code: &str, cmd: &SubmitOrder) -> Result<(), ApiError> {
    use gateway::runtime::OrderFlag;
    let taken = gateway::connectors::by_code(broker_code).map_or(&[][..], |c| c.manifest().order_flags);
    for (wanted, flag, name) in [(cmd.reduce_only, OrderFlag::ReduceOnly, "reduce-only"), (cmd.post_only, OrderFlag::PostOnly, "post-only")] {
        if wanted && !taken.contains(&flag) {
            return Err(ApiError {
                status: StatusCode::UNPROCESSABLE_ENTITY,
                message: format!("{broker_code} does not take {name} orders"),
            });
        }
    }
    Ok(())
}

/// The longest the margin check waits for the venue.
/// A late answer lets the order through: the venue checks margin itself.
const MARGIN_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Checks the order against the margin the venue says is free.
/// `None`: it fits, it only reduces, the venue has no margin account, or the venue did not answer.
async fn margin_refusal(
    state: &AppState,
    broker_code: &str,
    environment: &str,
    account_ref: &str,
    broker_symbol: &str,
    cmd: &SubmitOrder,
) -> Option<RiskRejection> {
    if cmd.reduce_only {
        return None;
    }
    let adapter = state.registry().get(broker_code, environment)?;
    match tokio::time::timeout(MARGIN_CHECK_TIMEOUT, adapter.order_capacity(account_ref, broker_symbol)).await {
        Ok(Ok(Some(capacity))) => over_capacity(&capacity, cmd),
        Ok(Ok(None)) => None,
        Ok(Err(err)) => {
            warn!(broker_code, symbol = broker_symbol, error = %err, "margin check skipped: the venue gave no trade sizes");
            None
        }
        Err(_) => {
            warn!(broker_code, symbol = broker_symbol, "margin check skipped: the venue did not answer in time");
            None
        }
    }
}

/// The refusal of an order larger than the venue's free margin allows on its side.
pub(crate) fn over_capacity(capacity: &gateway::margin::OrderCapacity, cmd: &SubmitOrder) -> Option<RiskRejection> {
    let side = cmd.side.as_str();
    let max = capacity.max_for(side);
    if cmd.quantity <= max * (1.0 + 1e-9) {
        return None;
    }
    let mode = match capacity.leverage.mode {
        gateway::margin::MarginMode::Cross => "cross",
        gateway::margin::MarginMode::Isolated => "isolated",
    };
    Some(RiskRejection {
        code: "insufficient_margin".into(),
        message: format!(
            "not enough free margin: the account can {side} at most {max} {} at {}x {mode}",
            capacity.symbol, capacity.leverage.value
        ),
    })
}

/// Market and limit: always Native. Stop-limit: Native or Refused.
/// Stop: Native, else Synthetic. Trailing stop: always Synthetic.
/// An unknown connector lists no native types.
pub fn placement(broker_code: &str, order_type: OrderType) -> Placement {
    let native = gateway::connectors::by_code(broker_code).map_or(&[][..], |c| c.manifest().native_order_types);
    placement_in(native, order_type)
}

fn placement_in(native: &[gateway::runtime::OrderType], order_type: OrderType) -> Placement {
    use gateway::runtime::OrderType as Venue;
    let wanted = match order_type {
        OrderType::Market | OrderType::Limit => return Placement::Native,
        OrderType::Stop => Venue::Stop,
        OrderType::StopLimit => Venue::StopLimit,
        OrderType::TrailingStop => return Placement::Synthetic,
    };
    if native.contains(&wanted) {
        Placement::Native
    } else if order_type == OrderType::StopLimit {
        Placement::Refused
    } else {
        Placement::Synthetic
    }
}

/// The value price of a trailing stop: the fresh two-sided mark.
/// It has no price of its own. No fresh mark refuses it, except on a band-exempt venue.
/// Any other order type needs none here.
pub(crate) fn trailing_price(marks: &crate::marks::MarkStore, cmd: &SubmitOrder, instrument_id: i64, band_exempt: bool) -> Result<Option<f64>, RiskRejection> {
    if cmd.order_type != OrderType::TrailingStop {
        return Ok(None);
    }
    let fresh = marks.get(instrument_id).filter(|m| {
        chrono::Utc::now().signed_duration_since(m.ts).to_std().map_or(true, |age| age <= guard::MAX_MARK_AGE)
    });
    match fresh {
        Some(mark) => Ok(Some(mark.mid())),
        None if band_exempt => Ok(None),
        None => Err(RiskRejection { code: "no_reference_price".into(), message: format!("no reference price within {}s", guard::MAX_MARK_AGE.as_secs()) }),
    }
}

/// How the broker call for a stored, `submitted` order went.
pub(crate) enum Routing {
    /// The venue took the order under this id. Carries the result of persisting the route.
    Taken(RouteResult, String),
    /// The venue or a missing adapter refused the order. The reject is booked.
    Rejected(ApiError),
    /// No definite answer. The order stays `submitted` for recon.
    Unknown(ApiError),
}

/// Sends a stored order to its broker and records the outcome (TX2).
/// `cancel_symbol` is the broker symbol that a cancel needs if the order closes while routing.
pub(crate) async fn route_stored(
    state: &AppState,
    auth: &AuthContext,
    order_id: Uuid,
    broker_code: &str,
    environment: &str,
    broker_req: &BrokerOrderRequest,
    cancel_symbol: &str,
) -> Result<Routing, ApiError> {
    // Find the adapter for this broker+environment combination.
    let adapter = match state.registry().get(broker_code, environment) {
        Some(a) => a,
        None => {
            warn!(broker_code = %broker_code, environment = %environment, "no adapter registered — order rejected");
            book_reject(state, order_id, format!("no adapter configured for {broker_code}/{environment}")).await;
            return Ok(Routing::Rejected(ApiError {
                status: StatusCode::SERVICE_UNAVAILABLE,
                message: format!("no adapter configured for {broker_code}/{environment}"),
            }));
        }
    };

    let broker_resp = match adapter.submit_order(broker_req).await {
        Ok(resp) => resp,
        Err(err) => match route_failure(&err) {
            RouteFailure::Rejected(msg) => {
                warn!(broker_code = %broker_code, error = %msg, "broker rejected order");
                book_reject(state, order_id, msg.clone()).await;
                return Ok(Routing::Rejected(ApiError {
                    status: StatusCode::BAD_GATEWAY,
                    message: format!("broker rejected order: {msg}"),
                }));
            }
            RouteFailure::Unknown => {
                error!(broker_code = %broker_code, error = %err, "adapter error routing order — left as Submitted for recon");
                return Ok(Routing::Unknown(ApiError {
                    status: StatusCode::BAD_GATEWAY,
                    message: format!("failed to route order to {broker_code}: {err}"),
                }));
            }
        },
    };

    info!(
        order_id = %order_id,
        external_order_id = %broker_resp.external_order_id,
        broker = %broker_code,
        "order routed to broker"
    );

    // Persist the OrderRouted event in TX2.
    //
    // A fast broker fill can race this write. `process_execution_report` in execution.rs
    // retries on the same version conflict. `persist_routed` re-reads, re-decides and retries too.
    // It does not trust the in-memory state from before the broker call.
    let result = persist_routed(state.pool(), state.event_bus(), order_id, broker_code, &broker_resp.external_order_id, &actor_for(auth)).await?;
    if let RouteResult::Terminal(status) = &result {
        // The order was canceled locally during the broker call, by a Kill or a strategy session end.
        // The venue holds an order that the OMS no longer tracks. Cancel it there too.
        if *status == OrderStatus::Canceled {
            warn!(order_id = %order_id, "order was cancelled while routing; cancelling it at the broker");
            if let Err(err) = adapter.cancel_order(&broker_resp.external_order_id, cancel_symbol).await {
                error!(order_id = %order_id, error = %err, "could not cancel at the broker an order cancelled while routing");
            }
        }
        // A fast fill or a cancel closed the order first.
        // The broker call succeeded and the terminal event is persisted, so this is success.
        info!(order_id = %order_id, status = ?status, "order reached a terminal state before routing could persist — treating as routed");
    }
    Ok(Routing::Taken(result, broker_resp.external_order_id))
}

/// Validates, risk-checks, stores and routes one order. Returns its OMS order id.
pub async fn submit(state: &AppState, auth: &AuthContext, mut req: SubmitOrderRequest, origin: Origin) -> Result<Uuid, ApiError> {
    match req.contingency.take() {
        None => submit_inner(state, auth, req, origin, true, Link::default(), None).await,
        Some(_) if req.allocation.is_some() => Err(ApiError {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            message: "a block order cannot be part of a bracket or OCO".to_string(),
        }),
        Some(_) if req.algo.is_some() => Err(ApiError {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            message: "an algo order cannot be part of a bracket or OCO".to_string(),
        }),
        Some(contingency) => crate::contingency::submit_contingent(state, auth, req, contingency, origin).await,
    }
}

/// A member of a bracket or OCO group. `exits`: the exit legs of a bracket, stored with the entry.
pub(crate) async fn submit_linked(
    state: &AppState,
    auth: &AuthContext,
    req: SubmitOrderRequest,
    origin: Origin,
    link: Link,
    exits: Option<crate::contingency::Exits>,
) -> Result<Uuid, ApiError> {
    submit_inner(state, auth, req, origin, true, link, exits).await
}

/// Whether the venue holds this kind of group itself.
fn holds_group(broker_code: &str, kind: gateway::runtime::Contingency) -> bool {
    gateway::connectors::by_code(broker_code).is_some_and(|c| c.manifest().native_contingencies.contains(&kind))
}

/// A flatten order of the kill switch. The kill scope authorizes it, so the
/// MFA and trade-grant checks are skipped. The risk gate still runs.
pub(crate) async fn submit_kill_flatten(state: &AppState, auth: &AuthContext, req: SubmitOrderRequest) -> Result<Uuid, ApiError> {
    submit_inner(state, auth, req, Origin::Flatten, false, Link::default(), None).await
}

/// What the risk gate needs besides the order: facts the caller already read.
pub(crate) struct GateFacts<'a> {
    pub quote_currency: &'a str,
    pub rules: risk::VenueRules,
    pub contract_size: f64,
    /// A strategy portfolio: the reference mark.
    pub strategy_mark: Option<crate::marks::Mark>,
    /// Any other portfolio: the price that values the order, or why there is none.
    pub price: Result<Option<f64>, RiskRejection>,
    /// An order to leave out of exposure: the stop being triggered.
    pub exclude_order: Option<Uuid>,
    pub phase: crate::compliance::Phase,
    pub instrument_class: &'a str,
    pub asset_class: &'a str,
    /// The order is a member of a group (bracket, OCO, roll).
    pub grouped: bool,
}

/// What the gate decided for an order that passed the risk checks.
pub(crate) enum Verdict {
    /// `checked`: the compliance rules that applied. Empty when none did.
    Pass { checked: Vec<String> },
    Hold { reason: String },
}

/// A compliance block, as the refusal that is recorded and shown.
pub(crate) fn compliance_blocked(rule_id: &str, message: &str) -> RiskRejection {
    RiskRejection { code: COMPLIANCE_BLOCKED.into(), message: format!("compliance:{rule_id}: {message}") }
}

pub(crate) const COMPLIANCE_BLOCKED: &str = "compliance_blocked";

/// Why a held order was canceled at its gate. A compliance block leads the reason.
pub(crate) fn gate_refusal(prefix: &str, rejection: &RiskRejection) -> String {
    if rejection.code == COMPLIANCE_BLOCKED {
        rejection.message.clone()
    } else {
        format!("{prefix}: {}", rejection.message)
    }
}

/// The reason an order shows when a compliance block refused it. Other refusals keep the code.
pub(crate) fn refusal_reason(rejection: &RiskRejection) -> String {
    if rejection.code == COMPLIANCE_BLOCKED {
        rejection.message.clone()
    } else {
        format!("{}: {}", rejection.code, rejection.message)
    }
}

/// The pre-trade gate: principal halt, strategy rules, portfolio state and limits.
/// Then the compliance rules, last. Existing risk refusals keep their codes.
/// Run it inside the order's transaction. It takes the portfolio row `FOR SHARE`,
/// then the advisory lock, then the `risk_limits` row. Compliance takes no lock.
pub(crate) async fn risk_gate(
    tx: &mut sqlx::PgConnection,
    state: &AppState,
    auth: &AuthContext,
    portfolio_id: Uuid,
    cmd: &SubmitOrder,
    origin: &Origin,
    facts: GateFacts<'_>,
) -> Result<Verdict, RiskCheckError> {
    let GateFacts { quote_currency, rules, contract_size, strategy_mark, price, exclude_order, phase, instrument_class, asset_class, grouped } = facts;
    let compliance_price = match (&price, &strategy_mark) {
        (Ok(Some(p)), _) => Some(*p),
        (_, Some(m)) if m.is_two_sided() => Some(m.mid()),
        (_, Some(m)) => m.last,
        _ => None,
    };
    let strategy = state.strategies().by_portfolio_id(portfolio_id);
    // The FOR UPDATE lock on the risk_limits row serializes concurrent submits
    // for the same portfolio and instrument scope until this transaction commits.
    // Read the strategy row now and lock it, whatever the earlier snapshot said.
    // Its state may have changed since then, for example by a Kill.
    // The lock serializes its submits and its session-end cancels.
    // A portfolio that the snapshot missed still belongs to the strategy.
    // A closed portfolio takes no new order, except a flatten (it only reduces)
    // or an order the venue reports that the OMS did not place.
    if !matches!(origin, Origin::Flatten | Origin::External) {
        let status: Option<String> = sqlx::query_scalar("SELECT status FROM portfolio WHERE id = $1")
            .bind(portfolio_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(RiskCheckError::Data)?;
        if status.as_deref() == Some("CLOSED") {
            return Err(RiskCheckError::Rejected(RiskRejection {
                code: "portfolio_closed".into(),
                message: "the portfolio is closed".into(),
            }));
        }
    }
    // A halted person sends nothing, except a flatten (it only reduces).
    // A strategy's halt is its own state, so skip it.
    let halted = if strategy.is_some() || matches!(origin, Origin::Flatten) {
        Ok(false)
    } else {
        crate::portfolio_risk::principal_halted(&mut *tx, auth.principal_id).await
    };
    let risk: Result<(), RiskCheckError> = match halted {
        Ok(true) => Err(RiskCheckError::Rejected(RiskRejection {
            code: "principal_halted".into(),
            message: "you are halted: resume first".into(),
        })),
        Err(e) => Err(RiskCheckError::Data(e)),
        Ok(false) => match strategies::by_portfolio(&mut *tx, portfolio_id).await {
            Ok(Some(locked)) => {
                let gates = (|| {
                    if strategy.is_none() {
                        return Err(RiskRejection {
                            code: "strategy_registry".into(),
                            message: "the strategy registry is not loaded; retry".into(),
                        });
                    }
                    guard::may_trade(&locked, auth.principal_id)?;
                    guard::session_gate(origin, state.fix_sessions().is_live(&locked.code))
                })();
                match gates {
                    Ok(()) => guard::check(&mut *tx, &locked, cmd, quote_currency, rules, strategy_mark, contract_size, state.marks(), exclude_order).await,
                    Err(rejection) => Err(RiskCheckError::Rejected(rejection)),
                }
            }
            Ok(None) => match price {
                Ok(price) => {
                    RiskEngine::new(PgRiskDataProvider::with_marks(&mut *tx, state.marks().clone()).excluding(exclude_order))
                        .check_submit_at(portfolio_id, cmd, contract_size, crate::risk_engine::order_price(cmd, price))
                        .await
                }
                Err(rejection) => Err(RiskCheckError::Rejected(rejection)),
            },
            Err(e) => Err(RiskCheckError::Data(e)),
        },
    };
    risk?;

    let ctx = crate::compliance::Ctx {
        phase,
        instrument_class: instrument_class.to_string(),
        asset_class: asset_class.to_string(),
        price: crate::risk_engine::order_price(cmd, compliance_price),
        contract_size,
        quote_currency: quote_currency.to_string(),
        flatten: matches!(origin, Origin::Flatten),
        strategy: strategy.is_some(),
        grouped,
        exclude_order,
    };
    compliance_gate(tx, auth, portfolio_id, cmd, &ctx).await
}

/// The compliance rules for one order. `risk_gate` runs it last. A roll runs it for each leg,
/// because a roll does not use `risk_gate`.
pub(crate) async fn compliance_gate(
    tx: &mut sqlx::PgConnection,
    auth: &AuthContext,
    portfolio_id: Uuid,
    cmd: &SubmitOrder,
    ctx: &crate::compliance::Ctx,
) -> Result<Verdict, RiskCheckError> {
    match crate::compliance::decide(&mut *tx, auth, portfolio_id, cmd, ctx).await.map_err(RiskCheckError::Data)? {
        risk::compliance::Decision::Pass { checked } => Ok(Verdict::Pass { checked }),
        risk::compliance::Decision::Hold { reason } => Ok(Verdict::Hold { reason }),
        risk::compliance::Decision::Block { rule_id, message } => Err(RiskCheckError::Rejected(compliance_blocked(&rule_id, &message))),
    }
}

async fn submit_inner(
    state: &AppState,
    auth: &AuthContext,
    mut req: SubmitOrderRequest,
    origin: Origin,
    check_trade: bool,
    link: Link,
    exits: Option<crate::contingency::Exits>,
) -> Result<Uuid, ApiError> {
    info!(?req, principal_id = %auth.principal_id, "submit order received");
    if check_trade {
        crate::authz::require_mfa(auth)?;
    }
    let pool = state.pool().clone();
    let event_store = OrderEventStore::new(pool.clone());
    let order_id = Uuid::parse_str(&req.order_id).map_err(|_| ApiError {
        status: StatusCode::BAD_REQUEST,
        message: "order_id must be a UUID".to_string(),
    })?;
    let portfolio_id = Uuid::parse_str(&req.portfolio_id).map_err(|_| ApiError {
        status: StatusCode::BAD_REQUEST,
        message: "portfolio_id must be a UUID".to_string(),
    })?;
    // The portfolio of a reported strategy is reported-only.
    // Its fills arrive over the reporting API, never through the OMS order path.
    if !matches!(origin, Origin::External) {
        let reported: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM strategy WHERE portfolio_id = $1 AND mode = 'REPORTED')",
        )
        .bind(portfolio_id)
        .fetch_one(&pool)
        .await
        .map_err(|e| crate::handlers::internal("database error", e))?;
        if reported {
            return Err(ApiError {
                status: StatusCode::CONFLICT,
                message: "portfolio belongs to a self-managed reported strategy".to_string(),
            });
        }
    }
    // Only the strategy trades the portfolio of a strategy.
    // Its orders may name the instrument by broker symbol and broker code (`venue`).
    // The broker code also picks the strategy's account for that broker.
    let strategy = state.strategies().by_portfolio_id(portfolio_id);
    if let Some(s) = &strategy {
        guard::may_trade(s, auth.principal_id).map_err(|r| risk_api_error(order_id, r))?;
    }
    let strategy_route = match &strategy {
        Some(s) => strategy_route(&pool, s, &req).await?,
        None => None,
    };

    // instrument.id is a BIGINT surrogate key, not a UUID.
    // The request may name the instrument by symbol. The command below carries only the id.
    let instrument_id_bigint = match strategy_route {
        Some((_, instrument_id)) => instrument_id,
        None => resolve_instrument_ref(&pool, &req).await?,
    };
    // A strategy order keeps its own route.
    // Any other order trades only through the venue grants of the portfolio.
    // An explicit account_id must be one of them. Otherwise the single granted venue that lists the instrument is used.
    let grants = match strategy_route {
        Some(_) => None,
        None => {
            let mut conn = pool.acquire().await.map_err(|e| crate::handlers::internal("database error", e))?;
            Some(
                crate::grants::store::active_for_portfolio(&mut conn, portfolio_id)
                    .await
                    .map_err(|e| crate::handlers::internal("failed to load trading grants", e))?,
            )
        }
    };
    let account_id: Uuid = match (strategy_route, &grants) {
        (Some((account, _)), _) => account,
        (None, Some(grants)) => granted_account(&pool, state.contract_routes(), portfolio_id, instrument_id_bigint, req.account_id.as_deref(), grants).await?,
        (None, None) => return Err(crate::handlers::internal("trading grants not loaded", "grants missing for non-strategy order")),
    };
    let fix_cl_ord_id = match &origin {
        Origin::Fix { cl_ord_id } => Some(cl_ord_id.clone()),
        _ => None,
    };

    // A block order: check its plan before anything is written.
    let allocation = req.allocation.take();
    let algo_req = req.algo.take();
    // Refused first: a block has its own checks and they must not decide for an algo order.
    if algo_req.is_some() && allocation.is_some() {
        return Err(ApiError {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            message: "an algo order cannot be a block order".to_string(),
        });
    }
    // Boundary to domain: put the resolved account into the pure SubmitOrder command.
    let mut cmd = req.into_command(account_id.to_string(), instrument_id_bigint);
    cmd.parent_order_id = link.parent.map(|p| p.to_string());
    if (cmd.reduce_only || cmd.post_only) && (algo_req.is_some() || allocation.is_some()) {
        return Err(ApiError {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            message: "reduce-only and post-only apply to single orders, not to algo or block orders".to_string(),
        });
    }
    let block = match &allocation {
        Some(request) => {
            let grouped = link.parent.is_some() || link.contingency.is_some() || exits.is_some();
            crate::allocations::gate::refuse_unsupported(&origin, cmd.order_type, strategy.is_some(), grouped)?;
            Some(crate::allocations::gate::parse(request, portfolio_id, cmd.quantity)?)
        }
        None => None,
    };

    // Pre-flight: resolve the routing coordinates of the account.
    // This validates the instrument mapping before anything is committed to the event store.
    let AccountRoute { broker_code, environment, broker_connection_code, external_account_ref } = account_route(&pool, account_id).await?;

    // Validate that the instrument is ACTIVE.
    // Also fetch the metadata that risk and routing need:
    // `contract_size` (the notional multiplier: 100 for options, 1 otherwise)
    // and `instrument_class` (for option-specific order rules).
    let instrument_row = sqlx::query(
        "SELECT instrument_class, status, symbol, asset_class, venue, currency, \
                contract_size::double precision AS contract_size, lot_size::float8 AS lot_size \
         FROM instrument WHERE id = $1"
    )
    .bind(instrument_id_bigint)
    .fetch_optional(&pool)
    .await
    .map_err(|err| ApiError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: format!("failed to validate instrument: {:?}", err),
    })?
    .ok_or_else(|| ApiError {
        status: StatusCode::UNPROCESSABLE_ENTITY,
        message: "instrument not found".to_string(),
    })?;

    let instrument_status: String = instrument_row.get("status");
    if instrument_status != "ACTIVE" {
        return Err(ApiError {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            message: "instrument not active".to_string(),
        });
    }
    let instrument_class: String = instrument_row.get("instrument_class");
    let asset_class: String = instrument_row.get::<Option<String>, _>("asset_class").unwrap_or_default();
    let contract_size: f64 = instrument_row.get("contract_size");
    if let Some(grants) = &grants {
        let facts = crate::grants::OrderFacts {
            connection: broker_connection_code.clone(),
            instrument_class: Some(instrument_class.clone()),
            at: chrono::Utc::now(),
        };
        crate::grants::check(&facts, grants).map_err(|crate::grants::Denied(message)| ApiError {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            message,
        })?;
    }

    connector_trades(&broker_code, &instrument_class)?;
    venue_takes_flags(&broker_code, &cmd)?;
    let placed = placement(&broker_code, cmd.order_type);
    if placed == Placement::Refused {
        let kind = if cmd.order_type == OrderType::StopLimit { "stop-limit" } else { "stop" };
        return Err(ApiError {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            message: format!("{broker_code} does not hold {kind} orders"),
        });
    }
    let exit_stop_placement = exits.as_ref().map(|x| placement(&broker_code, x.stop_type()));
    // A group goes natively if the venue holds that kind, and holds each of its orders.
    let natively = link.native
        && placed == Placement::Native
        && match (&exits, link.contingency) {
            (Some(_), _) => {
                holds_group(&broker_code, gateway::runtime::Contingency::Bracket)
                    && matches!(cmd.order_type, OrderType::Market | OrderType::Limit)
                    && exit_stop_placement == Some(Placement::Native)
            }
            (None, Some(crate::contingency::OCO)) => holds_group(&broker_code, gateway::runtime::Contingency::Oco),
            _ => false,
        };
    let link = Link { native: natively, ..link };
    let synthetic = placed == Placement::Synthetic;
    if synthetic && cmd.time_in_force != TimeInForce::Gtc {
        return Err(ApiError {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            message: "a synthetic stop must be good till canceled (time_in_force=gtc)".to_string(),
        });
    }

    // Options route to Alpaca as single-leg contract orders. These accept only a `day` time-in-force.
    // Reject any other value up front with a clear message.
    if instrument_class == "OPTION" && !matches!(cmd.time_in_force, TimeInForce::Day) {
        return Err(ApiError {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            message: "option orders require time_in_force=day".to_string(),
        });
    }

    let principal_id = auth.principal_id;
    info!(principal_id = %principal_id, "resolved principal");

    // Require orders.create on the target portfolio.
    // The role allows it, the access row has can_trade, and the person holds the `orders` grant.
    if check_trade {
        let decision = crate::authz::check(&pool, principal_id, crate::authz::Permission::OrdersCreate, portfolio_id)
            .await
            .map_err(|err| crate::handlers::internal("failed to check grant", err))?;

        info!(?decision, portfolio_id = %portfolio_id, account_id = %account_id, "checked trade grant");

        decision.map_err(|denied| denied.into_api("unauthorized"))?;
    }
    // A block also needs can_allocate here and orders_create on every child.
    if let Some(block) = &block {
        crate::allocations::gate::authorize(&pool, auth, portfolio_id, block).await?;
    }
    // An option also needs the `options` grant.
    // The catalog has no combo instrument class, so OPTION is the only class to check.
    if instrument_class == "OPTION" {
        crate::authz::require_grant(&pool, auth, crate::access_grants::GrantKey::Options).await?;
    }

    // Only an authorized order may make the OMS ask a broker about a contract.
    // A listed contract may lack the row for this broker. Resolve it now.
    ensure_route(state, instrument_id_bigint, &broker_code).await?;

    // Validate that the broker mapping exists and is tradeable. Fetch the broker symbol.
    // The lookup uses `broker_instrument`, the broker routing mapping.
    let broker_instrument_row = sqlx::query(
        "SELECT broker_symbol, native_id, min_quantity::float8 AS min_quantity \
         FROM broker_instrument \
         WHERE instrument_id = $1 AND broker_code = $2 AND is_tradeable = true"
    )
    .bind(instrument_id_bigint)
    .bind(&broker_code)
    .fetch_optional(&pool)
    .await
    .map_err(|err| ApiError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: format!("failed to validate broker instrument mapping: {:?}", err),
    })?
    .ok_or_else(|| ApiError {
        status: StatusCode::UNPROCESSABLE_ENTITY,
        message: format!("no tradeable mapping for instrument on broker {broker_code}"),
    })?;

    let broker_symbol: String = broker_instrument_row.get("broker_symbol");
    let broker_native_id: Option<String> = broker_instrument_row.get("native_id");

    // This check covers only the broker's own floor: reject below its minimum order size.
    // The size is synced from the broker, for example Alpaca min_order_size. NULL means no minimum.
    // Admin caps (max order and position quantity and notional) are policy, not broker facts.
    // They live in risk_limits. The risk engine enforces them in check_submit below,
    // per (portfolio, account, instrument).
    let min_quantity: Option<f64> = broker_instrument_row.get("min_quantity");
    if let Some(min) = min_quantity {
        if cmd.quantity < min {
            return Err(ApiError {
                status: StatusCode::UNPROCESSABLE_ENTITY,
                message: format!("quantity {} below broker minimum {min}", cmd.quantity),
            });
        }
    }

    // An algo parent: check the request and read the arrival price. Nothing is written yet.
    // The window is its lifetime, so the stored time in force is gtc.
    let algo = match &algo_req {
        Some(request) => {
            let ctx = crate::algos::place::Context {
                origin: &origin,
                strategy: strategy.is_some(),
                grouped: link.parent.is_some() || link.contingency.is_some() || exits.is_some(),
                block: block.is_some(),
            };
            let venue: Option<String> = instrument_row.get("venue");
            let algo = crate::algos::place::check_and_arm(state, &ctx, request, &cmd, venue.as_deref(), Utc::now()).await?;
            cmd.time_in_force = TimeInForce::Gtc;
            Some(algo)
        }
        None => None,
    };
    let link = Link { algo: algo.is_some(), ..link };

    // Look up the reference price of a strategy order before the transaction.
    // Waiting for a first quote then never holds the lock on the strategy row.
    let rules = venue_rules(&broker_code);
    let quote_currency: String = instrument_row.get("currency");
    let mark = match &strategy {
        Some(s) => {
            let inst = dataprovider::InstrumentRef {
                id: instrument_id_bigint,
                symbol: instrument_row.get("symbol"),
                instrument_class: Some(instrument_class.clone()),
                asset_class: instrument_row.get("asset_class"),
                venue: instrument_row.get("venue"),
            };
            match guard::reference(state, s, &inst, rules.band_exempt).await {
                Ok(mark) => mark,
                Err(rejection) => {
                    record_rejection(state, auth, order_id, cmd.clone(), &broker_connection_code, &origin, &fix_cl_ord_id, &rejection).await?;
                    return Err(risk_api_error(order_id, rejection));
                }
            }
        }
        None => None,
    };

    // The venue's margin, before the transaction: the call never holds a lock.
    // A held stop and an algo parent send later, so the venue checks them then.
    if !synthetic && algo.is_none() && !matches!(origin, Origin::Flatten) {
        if let Some(rejection) = margin_refusal(state, &broker_code, &environment, &external_account_ref, &broker_symbol, &cmd).await {
            record_rejection(state, auth, order_id, cmd.clone(), &broker_connection_code, &origin, &fix_cl_ord_id, &rejection).await?;
            return Err(risk_api_error(order_id, rejection));
        }
    }

    // Start TX1.
    let mut tx = pool.begin().await.map_err(|err| ApiError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: format!("failed to start transaction: {:?}", err),
    })?;

    let exists: bool = query_scalar(
        "SELECT EXISTS (SELECT 1 FROM order_state WHERE order_id = $1)"
    )
    .bind(order_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|err| ApiError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: format!("failed to check order state: {:?}", err),
    })?;

    if exists {
        return Err(ApiError {
            status: StatusCode::CONFLICT,
            message: "order already exists".to_string(),
        });
    }

    // The second order of an OCO pair joins a pair whose first order is open and unfilled.
    // The anchor row is locked, so a fill on it either comes first (this order is refused)
    // or finds this order when it looks for its sibling.
    if let (Some(anchor), Some(crate::contingency::OCO)) = (link.parent, link.contingency) {
        let open: Option<(String, f64)> =
            sqlx::query_as("SELECT status, cum_qty::float8 FROM order_state WHERE order_id = $1 FOR UPDATE")
                .bind(anchor)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|e| crate::handlers::internal("failed to load the first order of the pair", e))?;
        let usable = open.is_some_and(|(status, cum)| cum <= 0.0 && !matches!(status.as_str(), "filled" | "canceled" | "rejected" | "expired"));
        if !usable {
            return Err(ApiError {
                status: StatusCode::CONFLICT,
                message: "the first order of the pair is already filled or closed".to_string(),
            });
        }
    }

    // Pre-trade risk check. It runs inside TX1 (see `risk_gate`).
    // A block is gated as a set: the staging portfolio and every child, in one lock order.
    let risk = match &block {
        Some(block) => {
            let block_facts = || GateFacts {
                quote_currency: &quote_currency,
                rules,
                contract_size,
                strategy_mark: None,
                price: trailing_price(state.marks(), &cmd, instrument_id_bigint, rules.band_exempt),
                exclude_order: None,
                phase: crate::compliance::Phase::Placement,
                instrument_class: &instrument_class,
                asset_class: &asset_class,
                grouped: false,
            };
            let lot = instrument_row.get::<Option<f64>, _>("lot_size");
            crate::allocations::gate::check_block(&mut tx, state, auth, &origin, &cmd, block, lot, block_facts)
                .await
                .map(|checked| Verdict::Pass { checked })
        }
        None => {
            let facts = GateFacts {
                quote_currency: &quote_currency,
                rules,
                contract_size,
                strategy_mark: mark,
                // The whole size is gated, at the arrival price when the order has no price of its own.
                price: match &algo {
                    Some(algo) => Ok(Some(algo.arrival_px)),
                    None => trailing_price(state.marks(), &cmd, instrument_id_bigint, rules.band_exempt),
                },
                exclude_order: None,
                phase: crate::compliance::Phase::Placement,
                instrument_class: &instrument_class,
                asset_class: &asset_class,
                grouped: link.parent.is_some() || link.contingency.is_some() || exits.is_some(),
            };
            risk_gate(&mut tx, state, auth, portfolio_id, &cmd, &origin, facts).await
        }
    };
    let (checked, hold) = match risk {
        Ok(Verdict::Pass { checked }) => (checked, None),
        Ok(Verdict::Hold { reason }) => (Vec::new(), Some(reason)),
        Err(RiskCheckError::Rejected(rejection)) => {
            // Release this transaction's locks, then keep the refusal on record.
            drop(tx);
            record_rejection(state, auth, order_id, cmd.clone(), &broker_connection_code, &origin, &fix_cl_ord_id, &rejection).await?;
            return Err(risk_api_error(order_id, rejection));
        }
        Err(RiskCheckError::Data(err)) => {
            return Err(ApiError {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: format!("failed to evaluate pre-trade risk: {:?}", err),
            })
        }
    };

    // Create an empty aggregate.
    let aggregate = OrderAggregate::empty();
    let metadata = EventMetadata {
        event_id: Uuid::new_v4().into(),
        timestamp: Utc::now(),
        actor: actor_for(&auth),
        occurred_at: None,
    };

    // Run the state machine and decide whether the order may proceed.
    let mut events = aggregate
        .decide(OrderCommand::SubmitOrder(cmd), metadata)
        .map_err(map_rejection_to_api_error)?;


    // Apply the events that the state machine returns.
    let mut applied = OrderAggregate::empty();
    for event in &events {
        applied.apply(event).map_err(|err| ApiError {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: format!("failed to apply domain event: {:?}", err),
        })?;
    }

    // A rule that applied leaves a record, next to the submit.
    if !checked.is_empty() {
        let version = applied.state.as_ref().map_or(1, |s| s.version + 1);
        let event = compliance_event(auth, &order_id.to_string(), version, "pass".to_string(), checked);
        applied.apply(&event).map_err(|err| crate::handlers::internal("failed to apply domain event", err))?;
        events.push(event);
    }

    // A hold stores the order and goes no further: no arming, no routing, until it is approved.
    let mut approval = None;
    if let Some(reason) = &hold {
        let minutes: i32 = sqlx::query_scalar("SELECT expires_after_minutes FROM portfolio_approval WHERE portfolio_id = $1")
            .bind(portfolio_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| crate::handlers::internal("failed to load the approval settings", e))?;
        let expires_at = Utc::now() + chrono::Duration::minutes(i64::from(minutes));
        let version = applied.state.as_ref().map_or(1, |s| s.version + 1);
        let checked = compliance_event(auth, &order_id.to_string(), version, format!("hold: {reason}"), Vec::new());
        applied.apply(&checked).map_err(|err| crate::handlers::internal("failed to apply domain event", err))?;
        let metadata = EventMetadata { event_id: Uuid::new_v4().to_string(), timestamp: Utc::now(), actor: actor_for(auth), occurred_at: None };
        let held = applied
            .decide(
                OrderCommand::HoldForApproval(HoldForApproval { order_id: order_id.to_string(), reason: reason.clone(), expires_at }),
                metadata,
            )
            .map_err(map_rejection_to_api_error)?;
        for event in &held {
            applied.apply(event).map_err(|err| crate::handlers::internal("failed to apply domain event", err))?;
        }
        events.push(checked);
        events.extend(held);
        approval = Some((reason.clone(), expires_at));
    }

    // An algo parent goes to `armed` too, as an algo that is not synthetic. The stop watcher never takes it.
    if link.algo && hold.is_none() {
        let metadata = EventMetadata { event_id: Uuid::new_v4().to_string(), timestamp: Utc::now(), actor: actor_for(auth), occurred_at: None };
        let started = applied
            .decide(OrderCommand::StartAlgo(StartAlgo { order_id: order_id.to_string() }), metadata)
            .map_err(map_rejection_to_api_error)?;
        for event in &started {
            applied.apply(event).map_err(|err| crate::handlers::internal("failed to apply domain event", err))?;
        }
        events.extend(started);
    }

    // A synthetic stop goes straight to `armed`. The OMS holds it and never routes it here.
    if synthetic && hold.is_none() {
        let metadata = EventMetadata { event_id: Uuid::new_v4().to_string(), timestamp: Utc::now(), actor: actor_for(auth), occurred_at: None };
        let armed = applied
            .decide(OrderCommand::ArmOrder(ArmOrder { order_id: order_id.to_string() }), metadata)
            .map_err(map_rejection_to_api_error)?;
        for event in &armed {
            applied.apply(event).map_err(|err| crate::handlers::internal("failed to apply domain event", err))?;
        }
        events.extend(armed);
    }


    // Clone the aggregate state, so `applied` stays usable for the RouteOrder command in TX2.
    let state_after_submit = applied.state.clone().ok_or(ApiError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "missing aggregate state after submit".to_string(),
    })?;

    insert_order_state(&mut tx, order_id, &state_after_submit, auth.principal_id, &broker_connection_code, &origin, &fix_cl_ord_id, link).await?;
    // The arrival price is the market now. A held order gets it at approval, an algo parent has its own.
    let arrival = crate::tca::arrival::price_for(state.marks().get_any(instrument_id_bigint), Utc::now());
    if hold.is_none() && !link.algo {
        let at = arrival;
        crate::tca::arrival::stamp(&mut tx, order_id, at).await.map_err(|e| crate::handlers::internal("failed to store the arrival price", e))?;
    }
    // The algo row goes in with the order: both commit, or neither.
    if let Some(mut algo) = algo {
        if hold.is_some() {
            algo.state = crate::algos::store::State::PendingApproval;
        }
        crate::algos::store::insert(&mut *tx, &algo)
            .await
            .map_err(|e| crate::handlers::internal("failed to store the algo", e))?;
    }
    // The plan goes in with the order: both commit, or neither.
    if let Some(block) = &block {
        crate::allocations::plan::save_plan(&mut tx, order_id, block.mode, &block.legs, auth.principal_id)
            .await
            .map_err(|e| crate::handlers::internal("failed to store the allocation plan", e))?;
    }
    if let Some((reason, expires_at)) = &approval {
        sqlx::query("UPDATE order_state SET approval_reason = $2, approval_expires_at = $3 WHERE order_id = $1")
            .bind(order_id)
            .bind(reason)
            .bind(expires_at)
            .execute(&mut *tx)
            .await
            .map_err(|e| crate::handlers::internal("failed to store the approval hold", e))?;
    }
    // The exit legs of a bracket are stored with the entry, so a fast fill finds them.
    let exit_legs = match (&exits, exit_stop_placement) {
        (Some(exits), Some(stop_placement)) => {
            crate::contingency::insert_exits(&mut tx, auth, &state_after_submit, &broker_connection_code, &origin, exits, stop_placement, natively, arrival).await?
        }
        _ => Vec::new(),
    };


    // Collect the events to store in order_event.
    let mut new_events = Vec::with_capacity(events.len());
    for event in &events {
        new_events.push(domain_event_to_new_event(event)?);
    }

    // Log the events. They can recover state later and they fill the audit trail.
    let appended = event_store
        .append_events_in_tx(&mut tx, order_id, 0, &new_events)
        .await
        .map_err(|err| {
            error!(error = ?err, order_id = %order_id, "failed to append order audit event");
            ApiError {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: format!("failed to append order audit event: {:?}", err),
            }
        })?;

    // Commit TX1.
    tx.commit().await.map_err(|err| ApiError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: format!("failed to commit transaction: {:?}", err),
    })?;

    publish_appended(state.event_bus(), order_id, &new_events, &appended);
    for (leg_id, events, appended) in &exit_legs {
        publish_appended(state.event_bus(), *leg_id, events, appended);
    }

    if hold.is_some() {
        info!(order_id = %order_id, "order held for approval");
        return Ok(order_id);
    }
    if synthetic {
        info!(order_id = %order_id, "synthetic stop armed");
        return Ok(order_id);
    }
    if link.algo {
        info!(order_id = %order_id, "algo parent started");
        state.event_bus().algo_poke().poke();
        return Ok(order_id);
    }
    if natively {
        // A bracket goes out now, with its exit legs. An OCO pair goes out when its second order is stored.
        if exits.is_some() {
            let group: Vec<Uuid> = std::iter::once(order_id).chain(exit_legs.iter().map(|l| l.0)).collect();
            crate::contingency::send_native(state, auth, &group).await?;
        }
        return Ok(order_id);
    }

    // --- TX2: route order to broker ---
    // The pre-flight block before TX1 resolved broker_code, environment,
    // external_account_ref and broker_symbol.
    let broker_req = BrokerOrderRequest {
        order_id: order_id.to_string(),
        symbol: broker_symbol.clone(),
        native_id: broker_native_id,
        quantity: state_after_submit.original_qty,
        side: state_after_submit.side.as_str().to_string(),
        order_type: state_after_submit.order_type.as_str().to_string(),
        time_in_force: state_after_submit.time_in_force.as_str().to_string(),
        limit_price: state_after_submit.limit_price,
        stop_price: state_after_submit.stop_price,
        external_account_ref,
        legs: vec![],
        reduce_only: state_after_submit.reduce_only,
        post_only: state_after_submit.post_only,
    };
    match route_stored(state, auth, order_id, &broker_code, &environment, &broker_req, &broker_symbol).await? {
        Routing::Taken(..) => {}
        Routing::Rejected(err) | Routing::Unknown(err) => return Err(err),
    }

    Ok(order_id)
}

/// What a trigger did.
#[derive(Debug, PartialEq)]
pub(crate) enum TriggerOutcome {
    /// The order went to the broker as a market order.
    Routed(Uuid),
    /// The risk gate refused it, or it cannot be sent. The stop is canceled with this reason.
    Canceled { reason: String },
    /// The order is no longer armed: a cancel, a kill or another pass got there first.
    AlreadyDone,
    /// The venue has no adapter now. Nothing changed: the stop stays armed for the next pass.
    Unavailable,
    /// The stop fired but the broker call gave no clear answer. The order stays `submitted`
    /// and an alert is raised.
    Unsettled,
}

/// A broker call that takes longer than this ends, so one slow venue cannot hold up other stops.
const STOP_ROUTE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Turns an armed stop into a market order and sends it. `fired_at` is the mark that crossed the stop.
/// The order row is locked, and the order must still be `armed` under that lock, so it goes out once.
/// The risk gate runs again, valued at `fired_at`. A refusal cancels the stop and sends nothing.
/// With no venue adapter the stop is not fired at all: it stays armed.
pub(crate) async fn trigger_stop(state: &AppState, order_id: Uuid, fired_at: f64) -> Result<TriggerOutcome, ApiError> {
    const ACTOR: &str = "stop_watch";
    let pool = state.pool().clone();
    // Everything that needs another connection is read before the transaction starts.
    let head: Option<(String, String)> = sqlx::query_as("SELECT account_id::text, instrument_id FROM order_state WHERE order_id = $1")
        .bind(order_id)
        .fetch_optional(&pool)
        .await
        .map_err(|e| crate::handlers::internal("failed to load order state", e))?;
    let Some((account_id, instrument_id)) = head else { return Ok(TriggerOutcome::AlreadyDone) };
    let account_id = Uuid::parse_str(&account_id).map_err(|e| crate::handlers::internal("bad account id", e))?;
    let instrument_id: i64 = instrument_id.parse().map_err(|e| crate::handlers::internal("bad instrument id", e))?;
    let SendFacts { route: AccountRoute { broker_code, environment, external_account_ref, .. }, quote_currency, contract_size, instrument_class, asset_class, mapping, .. } =
        send_facts(&pool, account_id, instrument_id).await?;
    // No adapter: do not fire. The stop stays armed and the next pass tries again.
    if mapping.is_some() && state.registry().get(&broker_code, &environment).is_none() {
        return Ok(TriggerOutcome::Unavailable);
    }

    let mut tx = pool.begin().await.map_err(|e| crate::handlers::internal("failed to start transaction", e))?;
    let row = sqlx::query(&format!(
        "SELECT {STATE_COLUMNS}, principal_id FROM order_state WHERE order_id = $1 FOR UPDATE"
    ))
    .bind(order_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| crate::handlers::internal("failed to load order state", e))?;
    let Some(row) = row else { return Ok(TriggerOutcome::AlreadyDone) };
    let stop = state_from_row(&row)?;
    // Only a synthetic stop fires. An armed algo parent is not one.
    if stop.status != OrderStatus::Armed || !stop.synthetic {
        return Ok(TriggerOutcome::AlreadyDone);
    }
    let auth = AuthContext {
        principal_id: row.get("principal_id"),
        principal_code: ACTOR.to_string(),
        auth_method: crate::auth::AuthMethod::ApiKey,
        mfa: false,
    };
    let portfolio_id = Uuid::parse_str(&stop.portfolio_id).map_err(|e| crate::handlers::internal("bad portfolio id", e))?;

    // A reason to cancel instead of send: no mapping, or the risk gate says no.
    let refusal = match &mapping {
        None => Some(format!("stop not sent: no tradeable mapping for the instrument on {broker_code}")),
        Some(_) => {
            let cmd = SubmitOrder {
                order_id: stop.order_id.clone(),
                client_order_id: stop.client_order_id.clone(),
                portfolio_id: stop.portfolio_id.clone(),
                account_id: stop.account_id.clone(),
                instrument_id: stop.instrument_id.clone(),
                side: stop.side,
                order_type: OrderType::Market,
                time_in_force: stop.time_in_force,
                limit_price: None,
                stop_price: None,
                trail_amount: None,
                trail_percent: None,
                quantity: stop.leaves_qty,
                parent_order_id: None,
                spread_price: false,
                reduce_only: stop.reduce_only,
                post_only: stop.post_only,
            };
            let facts = GateFacts {
                quote_currency: &quote_currency,
                rules: venue_rules(&broker_code),
                contract_size,
                strategy_mark: state.marks().get(instrument_id),
                price: Ok(Some(fired_at)),
                // The stop is working exposure. It must not count against itself.
                exclude_order: Some(order_id),
                phase: crate::compliance::Phase::Trigger,
                instrument_class: &instrument_class,
                asset_class: asset_class.as_deref().unwrap_or_default(),
                grouped: false,
            };
            gate_trigger(&mut tx, state, &auth, portfolio_id, &cmd, facts).await?.map(|rejection| {
                warn!(order_id = %order_id, code = %rejection.code, "triggered stop refused by risk");
                gate_refusal("stop not sent", &rejection)
            })
        }
    };

    let store = OrderEventStore::new(pool.clone());
    if let Some(reason) = refusal {
        let (events, appended) = cancel_locally(&mut tx, stop, Some(reason.clone()), ACTOR).await?;
        tx.commit().await.map_err(|e| crate::handlers::internal("failed to commit transaction", e))?;
        publish_appended(state.event_bus(), order_id, &events, &appended);
        let alert = alerts::NewAlert {
            kind: alerts::STOP_NOT_SENT,
            portfolio_id,
            instrument_id: Some(instrument_id),
            dedupe_key: format!("stop_not_sent:{order_id}"),
            payload: serde_json::json!({ "order_id": order_id, "reason": reason }),
        };
        if let Err(e) = alerts::raise(&pool, alert).await {
            error!(order_id = %order_id, error = %e, "cannot raise the stop alert");
        }
        return Ok(TriggerOutcome::Canceled { reason });
    }
    let (broker_symbol, native_id) = mapping.unwrap_or_default();

    let metadata = EventMetadata { event_id: Uuid::new_v4().to_string(), timestamp: Utc::now(), actor: ACTOR.to_string(), occurred_at: None };
    let events = OrderAggregate::from_state(stop.clone())
        .decide(OrderCommand::TriggerStop(TriggerStop { order_id: stop.order_id.clone(), at_price: fired_at }), metadata)
        .map_err(map_rejection_to_api_error)?;
    let mut applied = OrderAggregate::from_state(stop.clone());
    for event in &events {
        applied.apply(event).map_err(|e| crate::handlers::internal("failed to apply domain event", e))?;
    }
    let triggered = applied.state.ok_or_else(|| crate::handlers::internal("missing aggregate state after trigger", "no state"))?;
    // Keeps `stop_price` for history.
    sqlx::query("UPDATE order_state SET order_type = $2, status = $3, version = $4, updated_at = now() WHERE order_id = $1 AND version = $5")
        .bind(order_id)
        .bind(triggered.order_type.as_str())
        .bind(triggered.status.as_str())
        .bind(triggered.version)
        .bind(stop.version)
        .execute(&mut *tx)
        .await
        .map_err(|e| crate::handlers::internal("failed to update order state", e))?;
    // The order starts to work now: the market now is the new arrival price. Stale leaves NULL.
    let at = crate::tca::arrival::price_for(state.marks().get_any(instrument_id), Utc::now());
    crate::tca::arrival::restamp(&mut tx, order_id, at).await.map_err(|e| crate::handlers::internal("failed to store the arrival price", e))?;
    let new_events = events.iter().map(domain_event_to_new_event).collect::<Result<Vec<_>, _>>()?;
    let appended = store
        .append_events_in_tx(&mut tx, order_id, stop.version, &new_events)
        .await
        .map_err(|e| crate::handlers::internal("failed to append order audit event", e))?;
    tx.commit().await.map_err(|e| crate::handlers::internal("failed to commit transaction", e))?;
    publish_appended(state.event_bus(), order_id, &new_events, &appended);

    // TX2, as for a normal submit.
    let broker_req = BrokerOrderRequest {
        order_id: order_id.to_string(),
        symbol: broker_symbol.clone(),
        native_id,
        quantity: triggered.original_qty,
        side: triggered.side.as_str().to_string(),
        order_type: triggered.order_type.as_str().to_string(),
        time_in_force: triggered.time_in_force.as_str().to_string(),
        limit_price: None,
        stop_price: None,
        external_account_ref,
        legs: vec![],
        reduce_only: triggered.reduce_only,
        post_only: triggered.post_only,
    };
    Ok(send_held(state, &auth, order_id, portfolio_id, instrument_id, (&broker_code, &environment), &broker_req, &broker_symbol, alerts::STOP_NOT_SENT).await)
}

/// What a send needs from other tables: the route, the instrument facts and the venue symbol.
pub(crate) struct SendFacts {
    pub route: AccountRoute,
    pub quote_currency: String,
    pub contract_size: f64,
    pub instrument_class: String,
    pub asset_class: Option<String>,
    pub lot_size: Option<f64>,
    /// The venue symbol and native id. `None` if the instrument has no tradeable mapping on the route.
    pub mapping: Option<(String, Option<String>)>,
}

/// Reads `SendFacts`. Call it before a transaction starts: it uses other connections.
pub(crate) async fn send_facts(pool: &sqlx::PgPool, account_id: Uuid, instrument_id: i64) -> Result<SendFacts, ApiError> {
    let route = account_route(pool, account_id).await?;
    let (quote_currency, contract_size, instrument_class, asset_class, lot_size): (String, f64, String, Option<String>, Option<f64>) =
        sqlx::query_as("SELECT currency, contract_size::double precision, instrument_class, asset_class, lot_size::double precision FROM instrument WHERE id = $1")
            .bind(instrument_id)
            .fetch_one(pool)
            .await
            .map_err(|e| crate::handlers::internal("failed to load instrument", e))?;
    let mapping: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT broker_symbol, native_id FROM broker_instrument WHERE instrument_id = $1 AND broker_code = $2 AND is_tradeable = true")
            .bind(instrument_id)
            .bind(&route.broker_code)
            .fetch_optional(pool)
            .await
            .map_err(|e| crate::handlers::internal("failed to load broker instrument", e))?;
    Ok(SendFacts { route, quote_currency, contract_size, instrument_class, asset_class, lot_size, mapping })
}

/// The risk gate for an order the OMS sends on its own (a triggered stop, an exit leg, an algo child).
/// `Some(rejection)` is a refusal. The trigger phase never holds.
pub(crate) async fn gate_trigger(
    tx: &mut sqlx::PgConnection,
    state: &AppState,
    auth: &AuthContext,
    portfolio_id: Uuid,
    cmd: &SubmitOrder,
    facts: GateFacts<'_>,
) -> Result<Option<RiskRejection>, ApiError> {
    match risk_gate(tx, state, auth, portfolio_id, cmd, &Origin::Api, facts).await {
        Ok(verdict) => {
            debug_assert!(!matches!(verdict, Verdict::Hold { .. }));
            Ok(None)
        }
        Err(RiskCheckError::Rejected(rejection)) => Ok(Some(rejection)),
        Err(RiskCheckError::Data(e)) => Err(crate::handlers::internal("failed to evaluate pre-trade risk", e)),
    }
}

/// How a send of a stored order ended.
pub(crate) enum Delivery {
    /// The venue took it, or a fill or cancel closed the order first.
    Taken,
    /// The venue refused it. The reject is booked. The text is the reason.
    Refused(String),
    /// No clear answer. The order is `submitted`, one alert is raised and recon settles it.
    Unconfirmed,
}

/// Sends an order the OMS held (a triggered stop, a released exit leg, an algo child) and tells the operator when
/// the venue gives no clear answer. The order is then `submitted` and recon settles it.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn deliver(
    state: &AppState,
    auth: &AuthContext,
    order_id: Uuid,
    portfolio_id: Uuid,
    instrument_id: i64,
    (broker_code, environment): (&str, &str),
    broker_req: &BrokerOrderRequest,
    broker_symbol: &str,
    alert_kind: &'static str,
) -> Delivery {
    let pool = state.pool();
    let routed = tokio::time::timeout(STOP_ROUTE_TIMEOUT, route_stored(state, auth, order_id, broker_code, environment, broker_req, broker_symbol)).await;
    let why = match routed {
        Ok(Ok(Routing::Taken(..))) => return Delivery::Taken,
        // The venue refused it and the reject is booked: the order shows `rejected` with the reason.
        Ok(Ok(Routing::Rejected(err))) => return Delivery::Refused(err.message),
        Ok(Ok(Routing::Unknown(err))) | Ok(Err(err)) => err.message,
        Err(_) => format!("no answer from the venue in {} s", STOP_ROUTE_TIMEOUT.as_secs()),
    };
    // The order is `submitted` and recon will settle it. Tell the operator now.
    error!(order_id = %order_id, %why, "held order is sent but not confirmed");
    let alert = alerts::NewAlert {
        kind: alert_kind,
        portfolio_id,
        instrument_id: Some(instrument_id),
        dedupe_key: format!("{}:{order_id}", alert_kind.to_lowercase()),
        payload: serde_json::json!({ "order_id": order_id, "reason": why }),
    };
    if let Err(e) = alerts::raise(pool, alert).await {
        error!(order_id = %order_id, error = %e, "cannot raise the alert");
    }
    Delivery::Unconfirmed
}

/// `deliver`, as a trigger outcome.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn send_held(
    state: &AppState,
    auth: &AuthContext,
    order_id: Uuid,
    portfolio_id: Uuid,
    instrument_id: i64,
    route: (&str, &str),
    broker_req: &BrokerOrderRequest,
    broker_symbol: &str,
    alert_kind: &'static str,
) -> TriggerOutcome {
    match deliver(state, auth, order_id, portfolio_id, instrument_id, route, broker_req, broker_symbol, alert_kind).await {
        Delivery::Taken | Delivery::Refused(_) => TriggerOutcome::Routed(order_id),
        Delivery::Unconfirmed => TriggerOutcome::Unsettled,
    }
}

/// Sends an exit leg of a bracket that was released: the entry has filled and the leg is sized.
/// The risk gate runs again, valued at the leg's own price. A refusal cancels the leg, tells the operator
/// (the position is then unprotected) and sends nothing. A leg that is not `submitted` any more is left alone.
pub(crate) async fn route_released(state: &AppState, order_id: Uuid) -> Result<(), ApiError> {
    const ACTOR: &str = "contingency";
    let pool = state.pool().clone();
    let head: Option<(String, String)> = sqlx::query_as("SELECT account_id::text, instrument_id FROM order_state WHERE order_id = $1")
        .bind(order_id)
        .fetch_optional(&pool)
        .await
        .map_err(|e| crate::handlers::internal("failed to load order state", e))?;
    let Some((account_id, instrument_id)) = head else { return Ok(()) };
    let account_id = Uuid::parse_str(&account_id).map_err(|e| crate::handlers::internal("bad account id", e))?;
    let instrument_id: i64 = instrument_id.parse().map_err(|e| crate::handlers::internal("bad instrument id", e))?;
    let SendFacts { route: AccountRoute { broker_code, environment, external_account_ref, .. }, quote_currency, contract_size, instrument_class, asset_class, mapping, .. } =
        send_facts(&pool, account_id, instrument_id).await?;

    let mut tx = pool.begin().await.map_err(|e| crate::handlers::internal("failed to start transaction", e))?;
    let row = sqlx::query(&format!("SELECT {STATE_COLUMNS}, principal_id, external_order_id FROM order_state WHERE order_id = $1 FOR UPDATE"))
        .bind(order_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| crate::handlers::internal("failed to load order state", e))?;
    let Some(row) = row else { return Ok(()) };
    let leg = state_from_row(&row)?;
    if leg.status != OrderStatus::Submitted || row.get::<Option<String>, _>("external_order_id").is_some() {
        return Ok(());
    }
    let auth = AuthContext {
        principal_id: row.get("principal_id"),
        principal_code: ACTOR.to_string(),
        auth_method: crate::auth::AuthMethod::ApiKey,
        mfa: false,
    };
    let portfolio_id = Uuid::parse_str(&leg.portfolio_id).map_err(|e| crate::handlers::internal("bad portfolio id", e))?;

    let refusal = match &mapping {
        None => Some(format!("exit not sent: no tradeable mapping for the instrument on {broker_code}")),
        Some(_) => {
            let cmd = SubmitOrder {
                order_id: leg.order_id.clone(),
                client_order_id: leg.client_order_id.clone(),
                portfolio_id: leg.portfolio_id.clone(),
                account_id: leg.account_id.clone(),
                instrument_id: leg.instrument_id.clone(),
                side: leg.side,
                order_type: leg.order_type,
                time_in_force: leg.time_in_force,
                limit_price: leg.limit_price,
                stop_price: leg.stop_price,
                trail_amount: None,
                trail_percent: None,
                quantity: leg.leaves_qty,
                parent_order_id: None,
                spread_price: false,
                reduce_only: leg.reduce_only,
                post_only: leg.post_only,
            };
            let facts = GateFacts {
                quote_currency: &quote_currency,
                rules: venue_rules(&broker_code),
                contract_size,
                strategy_mark: state.marks().get(instrument_id),
                price: Ok(leg.limit_price.or(leg.stop_price)),
                // The leg is working exposure. It must not count against itself.
                exclude_order: Some(order_id),
                phase: crate::compliance::Phase::Trigger,
                instrument_class: &instrument_class,
                asset_class: asset_class.as_deref().unwrap_or_default(),
                grouped: false,
            };
            gate_trigger(&mut tx, state, &auth, portfolio_id, &cmd, facts).await?.map(|rejection| {
                warn!(order_id = %order_id, code = %rejection.code, "released exit leg refused by risk");
                gate_refusal("exit not sent", &rejection)
            })
        }
    };
    if let Some(reason) = refusal {
        let (events, appended) = cancel_locally(&mut tx, leg, Some(reason.clone()), ACTOR).await?;
        tx.commit().await.map_err(|e| crate::handlers::internal("failed to commit transaction", e))?;
        publish_appended(state.event_bus(), order_id, &events, &appended);
        let alert = alerts::NewAlert {
            kind: alerts::STOP_NOT_SENT,
            portfolio_id,
            instrument_id: Some(instrument_id),
            dedupe_key: format!("stop_not_sent:{order_id}"),
            payload: serde_json::json!({ "order_id": order_id, "reason": reason }),
        };
        if let Err(e) = alerts::raise(&pool, alert).await {
            error!(order_id = %order_id, error = %e, "cannot raise the exit alert");
        }
        return Ok(());
    }
    // The leg starts to work now.
    let at = crate::tca::arrival::price_for(state.marks().get_any(instrument_id), Utc::now());
    crate::tca::arrival::restamp(&mut tx, order_id, at).await.map_err(|e| crate::handlers::internal("failed to store the arrival price", e))?;
    tx.commit().await.map_err(|e| crate::handlers::internal("failed to commit transaction", e))?;
    let (broker_symbol, native_id) = mapping.unwrap_or_default();
    let broker_req = BrokerOrderRequest {
        order_id: order_id.to_string(),
        symbol: broker_symbol.clone(),
        native_id,
        quantity: leg.leaves_qty,
        side: leg.side.as_str().to_string(),
        order_type: leg.order_type.as_str().to_string(),
        time_in_force: leg.time_in_force.as_str().to_string(),
        limit_price: leg.limit_price,
        stop_price: leg.stop_price,
        external_account_ref,
        legs: vec![],
        reduce_only: leg.reduce_only,
        post_only: leg.post_only,
    };
    send_held(state, &auth, order_id, portfolio_id, instrument_id, (&broker_code, &environment), &broker_req, &broker_symbol, alerts::STOP_NOT_SENT).await;
    Ok(())
}

/// A cancel and what came with it.
#[derive(Debug)]
pub struct Cancelled {
    pub outcome: CancelOutcome,
    /// Children of an algo parent that could not be cancelled. The parent's cancel stands.
    pub warnings: Vec<String>,
    /// Children of an algo parent that got a cancel.
    pub children: Vec<Uuid>,
}

/// Cancels one order. The caller needs `orders.cancel_any` in its portfolio,
/// or `orders.cancel_own` for the caller's own order.
/// Both need `can_trade` on the portfolio grant.
pub async fn cancel(app_state: &AppState, auth: &AuthContext, order_id: Uuid, reason: Option<String>) -> Result<CancelOutcome, ApiError> {
    Ok(cancel_with_warnings(app_state, auth, order_id, reason).await?.outcome)
}

/// `cancel`, with the child cancel failures of an algo parent.
pub async fn cancel_with_warnings(app_state: &AppState, auth: &AuthContext, order_id: Uuid, reason: Option<String>) -> Result<Cancelled, ApiError> {
    info!(%order_id, principal_id = %auth.principal_id, "cancel order received");
    crate::authz::require_mfa(auth)?;
    require_order_grant(app_state.pool(), auth.principal_id, order_id, OrderAccess::Cancel).await?;
    cancel_full(app_state, auth, order_id, reason).await
}

pub(crate) async fn cancel_checked(app_state: &AppState, auth: &AuthContext, order_id: Uuid, reason: Option<String>) -> Result<CancelOutcome, ApiError> {
    Ok(cancel_full(app_state, auth, order_id, reason).await?.outcome)
}

/// The cancel itself. Kill path only: grant and MFA checks are skipped.
/// Cancelling a leg of an OCO pair cancels the other leg too.
/// An algo parent: its working children are cancelled after it, even when the parent is closed already.
pub(crate) async fn cancel_full(app_state: &AppState, auth: &AuthContext, order_id: Uuid, reason: Option<String>) -> Result<Cancelled, ApiError> {
    let first = cancel_one(app_state, auth, order_id, reason.clone()).await;
    let kids = crate::algos::cancel::cancel_children(app_state, auth, order_id, reason.as_deref().unwrap_or("algo canceled")).await;
    let outcome = match first {
        Ok(outcome) => outcome,
        // The parent was closed already but had working children: they are cancelled now.
        Err(e) if e.status == StatusCode::UNPROCESSABLE_ENTITY && !kids.cancelled.is_empty() => CancelOutcome::Requested,
        Err(e) => return Err(e),
    };
    let partners = crate::contingency::oco_partners(app_state.pool(), order_id)
        .await
        .map_err(|e| crate::handlers::internal("failed to load the OCO partner", e))?;
    for (partner, native) in partners {
        match cancel_one(app_state, auth, partner, reason.clone()).await {
            Ok(_) => {}
            // Closed meanwhile (an anchor's cancel closes its second order): done.
            Err(e) if e.status == StatusCode::UNPROCESSABLE_ENTITY => {}
            // A venue that holds the group may have cancelled the partner with this leg.
            Err(e) if native => warn!(order_id = %partner, error = %e.message, "partner cancel of a native group failed"),
            Err(e) => return Err(e),
        }
    }
    Ok(Cancelled { outcome, warnings: kids.failures, children: kids.cancelled })
}

/// One order's cancel, with its legs. An order that is at a venue gets a cancel request there.
pub(crate) async fn cancel_one(app_state: &AppState, auth: &AuthContext, order_id: Uuid, reason: Option<String>) -> Result<CancelOutcome, ApiError> {
    let pool = app_state.pool().clone();

    // Start the transaction.
    let mut tx = pool.begin().await.map_err(|err| ApiError {
       status: StatusCode::INTERNAL_SERVER_ERROR,
       message: format!("failed to start transaction: {:?}", err),
    })?;
    // The group's rows, in order id order, as a booking takes them: a cancel and a fill cannot wait on each other.
    crate::contingency::lock_group(&mut tx, order_id)
        .await
        .map_err(|e| crate::handlers::internal("failed to lock the order group", e))?;

    let row = sqlx::query(
        r#"
        SELECT
            order_id,
            client_order_id,
            portfolio_id,
            account_id,
            instrument_id,
            side,
            order_type,
            time_in_force,
            limit_price::double precision AS limit_price,
            stop_price::double precision AS stop_price,
            synthetic, trail_amount::double precision AS trail_amount,
            trail_percent::double precision AS trail_percent,
            trail_ref::double precision AS trail_ref, armed_at, reduce_only, post_only,
            original_qty::double precision AS original_qty,
            leaves_qty::double precision AS leaves_qty,
            cum_qty::double precision AS cum_qty,
            avg_px::double precision AS avg_px,
            status,
            resume_to_status,
            version,
            external_order_id,
            broker_connection_code,
            origin,
            parent_order_id,
            contingency
        FROM order_state
        WHERE order_id = $1
        "#
    )
    .bind(order_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|err| ApiError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: format!("failed to load order state: {:?}", err),
    })?;
    
    // match Optional
    let row = match row {
        Some(row) => row,
        None => {
            return Err(ApiError {
                status: StatusCode::NOT_FOUND,
                message: "order does not exist".to_string(),
            })
        }
    };

    // A leg of a roll is canceled with its roll.
    // The venue holds one order for the roll, not one per leg.
    // A leg of a bracket or an OCO pair has a `contingency` and can be canceled itself.
    if row.get::<Option<Uuid>, _>("parent_order_id").is_some() && row.get::<Option<String>, _>("contingency").is_none() {
        return Err(ApiError {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            message: "cancel the roll, not a leg".to_string(),
        });
    }

    // The order is already terminal. Nothing to cancel.
    let status_str: String = row.get("status");
    if matches!(status_str.as_str(), "filled" | "canceled" | "rejected" | "expired") {
        return Err(ApiError {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            message: format!("order is already terminal ({status_str}); cannot cancel"),
        });
    }

    // Broker-confirmed cancel. If the order is live at a venue, request the cancel there
    // and return 202 Accepted. The execution stream finalizes OrderCanceled when the broker confirms.
    // This avoids the race between a fill and a cancel.
    if let Some(ext) = row.get::<Option<String>, _>("external_order_id") {
        let broker_connection_code: String = row.get("broker_connection_code");
        let conn = sqlx::query(
            "SELECT broker_code, environment FROM broker_connection WHERE code = $1",
        )
        .bind(&broker_connection_code)
        .fetch_one(&pool)
        .await
        .map_err(|err| ApiError {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: format!("failed to load broker connection: {:?}", err),
        })?;
        let broker_code: String = conn.get("broker_code");
        let environment: String = conn.get("environment");

        let adapter = app_state
            .registry()
            .get(&broker_code, &environment)
            .ok_or_else(|| ApiError {
                status: StatusCode::SERVICE_UNAVAILABLE,
                message: format!("no adapter configured for {broker_code}/{environment}"),
            })?;

        // The broker symbol. Venues that scope cancels by symbol (Binance) need it.
        // Read it from the same broker_instrument row that the submit used.
        // order_state.instrument_id is TEXT (a stringified bigint). The mapping key is BIGINT.
        let instrument_id_num: i64 = row.get::<String, _>("instrument_id").parse().unwrap_or_default();
        let broker_symbol: String = sqlx::query_scalar(
            "SELECT broker_symbol FROM broker_instrument \
             WHERE instrument_id = $1 AND broker_code = $2 \
             LIMIT 1",
        )
        .bind(instrument_id_num)
        .bind(&broker_code)
        .fetch_optional(&pool)
        .await
        .map_err(|err| ApiError {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: format!("failed to resolve broker symbol: {:?}", err),
        })?
        .unwrap_or_default();

        adapter.cancel_order(&ext, &broker_symbol).await.map_err(|err| ApiError {
            status: StatusCode::BAD_GATEWAY,
            message: format!("broker rejected cancel: {err}"),
        })?;

        info!(order_id = %order_id, external_order_id = %ext, "cancel requested at broker; awaiting confirmation");
        return Ok(CancelOutcome::Requested);
    }

    // No external_order_id: the order never reached a broker. Cancel it locally, with no race.
    // Cancel the leg orders under this parent order in the same transaction.
    // A leg that is at a venue is left: the partner cancel in `cancel_checked` asks the venue for it.
    let actor = actor_for(auth);
    let had_fill = state_from_row(&row)?.cum_qty > 0.0;
    let mut published = vec![(order_id, cancel_locally(&mut tx, state_from_row(&row)?, reason.clone(), &actor).await?)];
    let legs = sqlx::query(&format!(
        "SELECT {STATE_COLUMNS} FROM order_state \
         WHERE parent_order_id = $1 AND status NOT IN ('filled', 'canceled', 'rejected', 'expired') \
         AND external_order_id IS NULL ORDER BY order_id FOR UPDATE"
    ))
    .bind(order_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| crate::handlers::internal("failed to load leg orders", e))?;
    for leg in &legs {
        let leg_id: Uuid = leg.get("order_id");
        published.push((leg_id, cancel_locally(&mut tx, state_from_row(leg)?, reason.clone(), &actor).await?));
    }

    tx.commit().await.map_err(|err| ApiError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: format!("failed to commit transaction: {:?}", err),
    })?;

    for (id, (new_events, appended)) in &published {
        publish_appended(app_state.event_bus(), *id, new_events, appended);
    }
    if had_fill {
        app_state.event_bus().alloc_poke().poke();
    }

    // return response
    Ok(CancelOutcome::Canceled)
}

/// Cancels an order that never reached a broker, inside `tx`.
/// It writes the state update and the event. The caller publishes after commit.
pub(crate) async fn cancel_locally(
    tx: &mut sqlx::PgConnection,
    state: OrderAggregateState,
    reason: Option<String>,
    actor: &str,
) -> Result<(Vec<NewOrderEvent>, crate::event_store::AppendResult), ApiError> {
    let order_id = Uuid::parse_str(&state.order_id).map_err(|e| crate::handlers::internal("bad order id", e))?;
    let aggregate = OrderAggregate::from_state(state.clone());
    let metadata = EventMetadata {
        event_id: Uuid::new_v4().to_string(),
        timestamp: Utc::now(),
        actor: actor.to_string(),
        occurred_at: None,
    };

    // Run the state machine and decide whether the order may proceed.
    let events = aggregate
        .decide(OrderCommand::CancelOrder(CancelOrder { order_id: order_id.to_string(), reason }), metadata)
        .map_err(map_rejection_to_api_error)?;

    let expected_version = state.version;
    let mut applied = OrderAggregate::from_state(state);

    for event in &events {
        applied.apply(event).map_err(|err| ApiError {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: format!("failed to apply domain event {:?}", err),
        })?;
    }

    let state = applied.state.ok_or(ApiError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "missing aggregate state after cancel".to_string(),
    })?;

    let updated = sqlx::query(
        r#"
        UPDATE order_state
        SET
          status = $2,
          resume_to_status = $3,
          version = $4,
          updated_at = $5
        WHERE order_id = $1 AND version = $6
        "#
    )
    .bind(order_id)
    .bind(state.status.as_str())
    .bind(state.resume_to_status.map(|status| status.as_str()))
    .bind(state.version)
    .bind(chrono::Utc::now())
    .bind(expected_version)
    .execute(&mut *tx)
    .await
    .map_err(|err| ApiError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: format!("failed to update order state: {:?}", err),
    })?;

    if updated.rows_affected() == 0 {
        return Err(ApiError {
            status: StatusCode::CONFLICT,
            message: "order state version mismatch".to_string(),
        });
    }

    // A canceled algo parent ends its algo, whatever path canceled it (cancel, kill, reject, timeout).
    crate::algos::store::set_state(&mut *tx, order_id, crate::algos::store::State::Canceled, None)
        .await
        .map_err(|e| crate::handlers::internal("failed to end the algo", e))?;

    let new_events = events.iter().map(domain_event_to_new_event).collect::<Result<Vec<_>, _>>()?;
    let appended = OrderEventStore::append_on(tx, order_id, expected_version, &new_events)
        .await
        .map_err(|err| {
            error!(error = ?err, order_id = %order_id, "failed to append order audit event");
            ApiError {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: format!("failed to append order audit event: {:?}", err),
            }
        })?;
    Ok((new_events, appended))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn placement_native_when_manifest_lists_it() {
        assert_eq!(placement("BINANCE", OrderType::Limit), Placement::Native);
        assert_eq!(placement("BINANCE", OrderType::Market), Placement::Native);
        // Binance spot holds the stop-limit only; IBKR TWS and Alpaca hold both stops.
        assert_eq!(placement("BINANCE", OrderType::StopLimit), Placement::Native);
        assert_eq!(placement("BINANCE", OrderType::Stop), Placement::Synthetic);
        for broker in ["IBKR_TWS", "ALPACA"] {
            assert_eq!(placement(broker, OrderType::Stop), Placement::Native, "{broker}");
            assert_eq!(placement(broker, OrderType::StopLimit), Placement::Native, "{broker}");
        }
    }

    #[test]
    fn placement_is_native_when_the_venue_lists_the_stop() {
        use gateway::runtime::OrderType as Venue;
        let stops = [Venue::Market, Venue::Limit, Venue::Stop];
        assert_eq!(placement_in(&stops, OrderType::Stop), Placement::Native);
        assert_eq!(placement_in(&stops, OrderType::StopLimit), Placement::Refused);
        assert_eq!(placement_in(&[], OrderType::Stop), Placement::Synthetic);
        assert_eq!(placement_in(&[Venue::StopLimit], OrderType::StopLimit), Placement::Native);
    }

    #[test]
    fn a_stop_limit_is_native_or_refused_never_synthetic() {
        for broker in ["BYBIT", "IBKR", "NO_SUCH_BROKER"] {
            assert_eq!(placement(broker, OrderType::StopLimit), Placement::Refused);
        }
    }

    #[test]
    fn a_stop_the_venue_cannot_hold_is_synthetic() {
        for broker in ["BYBIT", "IBKR", "BINANCE", "NO_SUCH_BROKER"] {
            assert_eq!(placement(broker, OrderType::Stop), Placement::Synthetic, "{broker}");
        }
    }

    #[test]
    fn a_trailing_stop_is_synthetic_everywhere() {
        for c in gateway::connectors::all() {
            assert_eq!(placement(c.manifest().code, OrderType::TrailingStop), Placement::Synthetic);
        }
    }

    #[test]
    fn placement_market_and_limit_are_native_everywhere() {
        for c in gateway::connectors::all() {
            let code = c.manifest().code;
            assert_eq!(placement(code, OrderType::Market), Placement::Native, "{code}");
            assert_eq!(placement(code, OrderType::Limit), Placement::Native, "{code}");
        }
        assert_eq!(placement("NO_SUCH_BROKER", OrderType::Limit), Placement::Native);
    }

    /// Against a disposable DB: a stop row keeps its stop price, a limit row has none.
    #[tokio::test]
    #[ignore]
    async fn stop_price_round_trips_through_order_state() {
        use crate::domain::orders::state::{OrderSide, OrderStatus, OrderType, TimeInForce};
        let pool = test_support::dev_pool().await;
        let code = test_support::seed_strategy(&pool).await;
        let (portfolio, principal): (Uuid, Uuid) = sqlx::query_as("SELECT portfolio_id, principal_id FROM strategy WHERE code = $1")
            .bind(&code)
            .fetch_one(&pool)
            .await
            .unwrap();
        let account = test_support::seed_account(&pool, portfolio).await;
        let connection: String =
            sqlx::query_scalar("SELECT broker_connection_code FROM account WHERE id = $1").bind(account).fetch_one(&pool).await.unwrap();
        let mut states = vec![];
        for (order_type, limit, stop) in [(OrderType::Stop, None, Some(95.5)), (OrderType::Limit, Some(100.0), None)] {
            let id = Uuid::new_v4();
            let state = OrderAggregateState {
                order_id: id.to_string(),
                client_order_id: "stop-test".into(),
                portfolio_id: portfolio.to_string(),
                account_id: account.to_string(),
                instrument_id: "1".into(),
                side: OrderSide::Sell,
                order_type,
                time_in_force: TimeInForce::Gtc,
                limit_price: limit,
                stop_price: stop,
                synthetic: false,
                trail_amount: None,
                trail_percent: None,
                trail_ref: None,
                armed_at: None,
                original_qty: 1.0,
                leaves_qty: 1.0,
                cum_qty: 0.0,
                avg_px: None,
                status: OrderStatus::Submitted,
                resume_to_status: None,
                version: 1,
                observed: false,
                reduce_only: false,
                post_only: false,
            };
            let id = Uuid::parse_str(&state.order_id).unwrap();
            let mut conn = pool.acquire().await.unwrap();
            insert_order_state(&mut conn, id, &state, principal, &connection, &Origin::Api, &None, Link::default()).await.unwrap();
            let row = sqlx::query(&format!("SELECT {STATE_COLUMNS} FROM order_state WHERE order_id = $1")).bind(id).fetch_one(&pool).await.unwrap();
            states.push((state, state_from_row(&row).unwrap()));
        }
        test_support::drop_orders(&pool, &code).await;
        test_support::drop_strategy(&pool, &code).await;
        assert_eq!(states[0].1.stop_price, Some(95.5));
        assert_eq!(states[0].1.order_type, OrderType::Stop);
        assert_eq!(states[1].1.stop_price, None);
        assert_eq!(states[0].0, states[0].1);
        assert_eq!(states[1].0, states[1].1);
    }

    #[test]
    fn venue_rules_come_from_the_connector_code_not_the_connection_code() {
        let tws = venue_rules("IBKR_TWS");
        assert!(tws.band_exempt && tws.per_currency_notional);
        // The connection code names no connector: nothing is exempted.
        assert_eq!(venue_rules("IBKR_TWS-PAPER"), risk::VenueRules::default());
        assert_eq!(venue_rules("ALPACA"), risk::VenueRules::default());
        assert_eq!(venue_rules("IBKR"), risk::VenueRules::default());
    }

    #[test]
    fn a_venue_reject_is_a_reject() {
        assert_eq!(
            route_failure(&BrokerError::BrokerRejected("insufficient balance".into())),
            RouteFailure::Rejected("insufficient balance".into())
        );
    }

    /// The order may have reached the venue: only recon may settle it.
    #[test]
    fn a_transport_error_is_not_a_reject() {
        assert_eq!(route_failure(&BrokerError::Network("timed out".into())), RouteFailure::Unknown);
        assert_eq!(route_failure(&BrokerError::NotConfigured("session down".into())), RouteFailure::Unknown);
    }
    use crate::strategies::test_support;

    pub(crate) fn request(portfolio_id: Uuid, symbol: &str, venue: &str) -> SubmitOrderRequest {
        serde_json::from_value(serde_json::json!({
            "order_id": Uuid::new_v4().to_string(),
            "client_order_id": "leg",
            "portfolio_id": portfolio_id.to_string(),
            "symbol": symbol,
            "venue": venue,
            "side": "buy",
            "order_type": "limit",
            "time_in_force": "gtc",
            "limit_price": 1.0,
            "quantity": 1.0,
        }))
        .unwrap()
    }

    /// Against the shared dev DB (read-only): the two legs of an arbitrage name
    /// different brokers and resolve to each broker's own account, and a broker
    /// the strategy has no connection for is refused with its reason.
    #[tokio::test]
    #[ignore]
    async fn two_legs_resolve_to_their_own_accounts() {
        let pool = test_support::dev_pool().await;
        let (symbol, instrument) = test_support::seed_pair(&pool, &["BINANCE", "BYBIT"]).await;
        let mut s = crate::strategies::tests::sample("s", "S", "OMS");
        let (binance, bybit) = (Uuid::new_v4(), Uuid::new_v4());
        s.connections.insert("BINANCE".into(), binance);
        s.connections.insert("BYBIT".into(), bybit);
        let leg1 = strategy_route(&pool, &s, &request(s.portfolio_id, &symbol, "BINANCE")).await;
        let leg2 = strategy_route(&pool, &s, &request(s.portfolio_id, &symbol, "BYBIT")).await;
        let e = strategy_route(&pool, &s, &request(s.portfolio_id, &symbol, "OKX")).await;
        test_support::drop_pair(&pool, instrument).await;
        assert_eq!((leg1.unwrap().unwrap().0, leg2.unwrap().unwrap().0), (binance, bybit));
        let e = e.unwrap_err();
        assert_eq!(e.message, "strategy has no connection for OKX");
    }

    /// Against the shared dev DB: a REST order on a strategy's portfolio from
    /// anyone but the strategy is refused before anything is stored.
    #[tokio::test]
    #[ignore]
    async fn a_rest_order_on_a_strategy_portfolio_from_another_principal_is_refused() {
        let pool = test_support::dev_pool().await;
        let code = test_support::seed_strategy(&pool).await;
        let state = test_support::state(pool.clone());
        state.strategies().reload(&pool).await.unwrap();
        let s = state.strategies().by_code(&code).unwrap();
        let other = AuthContext::machine(Uuid::new_v4(), "someone".into());
        let e = submit(&state, &other, request(s.portfolio_id, "BTCUSDT", "BINANCE"), Origin::Api).await.unwrap_err();
        assert!(e.message.contains("strategy_portfolio"), "{}", e.message);
        test_support::drop_strategy(&pool, &code).await;
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn order_into_reported_portfolio_is_refused() {
        let pool = crate::authz_schema_tests::migrated_db().await;
        let state = test_support::state(pool.clone());
        let me = Uuid::new_v4();
        sqlx::query("INSERT INTO principal (id, code, principal_type, status) VALUES ($1, 'rp-owner', 'HUMAN', 'ACTIVE')")
            .bind(me).execute(&pool).await.unwrap();
        let auth = AuthContext::machine(me, "rp-owner".into());
        let axum::Json(c) = crate::reported::strategy::create(
            axum::extract::State(state.clone()),
            axum::extract::Extension(auth.clone()),
            axum::Json(crate::reported::strategy::CreateReported { code: "rp".into(), name: "rp".into(), base_currency: None }),
        )
        .await
        .unwrap();
        let e = submit(&state, &auth, request(c.portfolio_id, "BTCUSDT", "BINANCE"), Origin::Api).await.unwrap_err();
        assert_eq!(e.status, StatusCode::CONFLICT);
        assert_eq!(e.message, "portfolio belongs to a self-managed reported strategy");
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM order_state").fetch_one(&pool).await.unwrap();
        assert_eq!(n, 0);
    }

    // ── Trading grants (reload DB) ───────────────────────────────────────────

    pub(crate) async fn g_connection(pool: &sqlx::PgPool, broker: &str) -> String {
        let code = format!("c-{}", Uuid::new_v4().simple());
        sqlx::query("INSERT INTO broker_connection (code, broker_code, environment, status) VALUES ($1, $2, 'PAPER', 'ACTIVE')")
            .bind(&code).bind(broker).execute(pool).await.unwrap();
        code
    }

    pub(crate) async fn g_instrument(pool: &sqlx::PgPool, suffix: &str) -> i64 {
        sqlx::query("INSERT INTO venue (code, name) VALUES ('CRYPTO', 'c') ON CONFLICT DO NOTHING").execute(pool).await.unwrap();
        sqlx::query("INSERT INTO currency (code, name) VALUES ('USDT', 'tether') ON CONFLICT DO NOTHING").execute(pool).await.unwrap();
        crate::handlers::tests::seed_instrument(pool, suffix).await
    }

    pub(crate) async fn g_list(pool: &sqlx::PgPool, instrument: i64, broker: &str) {
        sqlx::query("INSERT INTO broker_instrument (instrument_id, broker_code, broker_symbol, is_tradeable) VALUES ($1, $2, 'GT', true)")
            .bind(instrument).bind(broker).execute(pool).await.unwrap();
    }

    pub(crate) async fn grant_venues(pool: &sqlx::PgPool, pf: Uuid, conns: &[&str]) {
        let grants = conns.iter().map(|c| crate::grants::Grant::Venue { connection: c.to_string(), account_ref: None }).collect();
        let mut tx = pool.begin().await.unwrap();
        crate::grants::store::set_for_portfolio(&mut tx, &crate::groups_api::tests::admin(), pf, grants).await.unwrap();
        tx.commit().await.unwrap();
    }

    fn g_request(pf: Uuid, instrument: i64) -> SubmitOrderRequest {
        serde_json::from_value(serde_json::json!({
            "order_id": Uuid::new_v4().to_string(),
            "client_order_id": "g",
            "portfolio_id": pf.to_string(),
            "instrument_id": instrument.to_string(),
            "side": "buy",
            "order_type": "limit",
            "time_in_force": "gtc",
            "limit_price": 1.0,
            "quantity": 1.0,
        }))
        .unwrap()
    }

    async fn g_order_conn(pool: &sqlx::PgPool, pf: Uuid) -> Vec<String> {
        sqlx::query_scalar("SELECT broker_connection_code FROM order_state WHERE portfolio_id = $1")
            .bind(pf).fetch_all(pool).await.unwrap()
    }

    /// A trader who may trade (and view) the portfolio.
    pub(crate) async fn g_trader(pool: &sqlx::PgPool, pf: Uuid) -> AuthContext {
        let (me, code) = crate::handlers::tests::seed_principal(pool, "gt").await;
        sqlx::query("INSERT INTO principal_portfolio_grant (id, principal_id, portfolio_id, can_view, can_trade) VALUES ($1, $2, $3, true, true)")
            .bind(Uuid::new_v4()).bind(me).bind(pf).execute(pool).await.unwrap();
        AuthContext::machine(me, code)
    }

    pub(crate) async fn g_defaults(pool: &sqlx::PgPool, keys: &[crate::access_grants::GrantKey]) {
        let mut tx = pool.begin().await.unwrap();
        crate::access_grants::set_default_grants(&mut tx, &crate::groups_api::tests::admin(), keys).await.unwrap();
        tx.commit().await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn orders_grant_off_blocks_submit() {
        use crate::access_grants::GrantKey;
        let pool = crate::authz_schema_tests::migrated_db().await;
        let state = test_support::state(pool.clone());
        let pf = crate::groups_api::tests::portfolio(&pool).await;
        let me = g_trader(&pool, pf).await;
        let inst = g_instrument(&pool, "GO").await;
        let a = g_connection(&pool, "GTA").await;
        g_list(&pool, inst, "GTA").await;
        grant_venues(&pool, pf, &[&a]).await;
        g_defaults(&pool, &[GrantKey::Options]).await;
        let e = submit(&state, &me, g_request(pf, inst), Origin::Api).await.unwrap_err();
        assert_eq!((e.status, e.message.as_str()), (StatusCode::FORBIDDEN, "not granted: orders"));
        assert!(g_order_conn(&pool, pf).await.is_empty());
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn options_grant_blocks_option_order() {
        use crate::access_grants::GrantKey;
        let pool = crate::authz_schema_tests::migrated_db().await;
        let state = test_support::state(pool.clone());
        let pf = crate::groups_api::tests::portfolio(&pool).await;
        let me = g_trader(&pool, pf).await;
        let (spot, opt) = (g_instrument(&pool, "GS").await, g_instrument(&pool, "GP").await);
        sqlx::query("UPDATE instrument SET instrument_class = 'OPTION' WHERE id = $1").bind(opt).execute(&pool).await.unwrap();
        let a = g_connection(&pool, "GTA").await;
        g_list(&pool, spot, "GTA").await;
        g_list(&pool, opt, "GTA").await;
        grant_venues(&pool, pf, &[&a]).await;
        g_defaults(&pool, &[GrantKey::Orders]).await;
        let mut req = g_request(pf, opt);
        req.time_in_force = TimeInForce::Day;
        let e = submit(&state, &me, req, Origin::Api).await.unwrap_err();
        assert_eq!((e.status, e.message.as_str()), (StatusCode::FORBIDDEN, "not granted: options"));
        // a non-option order is not affected
        let r = submit(&state, &me, g_request(pf, spot), Origin::Api).await;
        assert!(r.as_ref().map_or_else(|e| !e.message.starts_with("not granted"), |_| true), "{r:?}");
        assert_eq!(g_order_conn(&pool, pf).await, vec![a]);
    }

    // ── Lazy contract routing ────────────────────────────────────────────────

    /// A fake broker routing that trades options only, and counts its lookups.
    struct FakeRouting {
        code: &'static str,
        calls: std::sync::atomic::AtomicUsize,
        behaviour: Behaviour,
    }

    #[derive(Clone, Copy)]
    enum Behaviour {
        Resolves,
        Fails,
        Hangs,
    }

    #[async_trait::async_trait]
    impl gateway::routing::ContractRouting for FakeRouting {
        fn broker_code(&self) -> &'static str {
            self.code
        }
        fn trades(&self, _: &str, kind: gateway::md::contracts::ContractKindTag) -> bool {
            kind == gateway::md::contracts::ContractKindTag::Options
        }
        async fn route(&self, c: &gateway::routing::ContractRef) -> Result<gateway::routing::BrokerRoute, String> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match self.behaviour {
                Behaviour::Resolves => {}
                Behaviour::Fails => return Err("no such contract".to_string()),
                Behaviour::Hangs => std::future::pending::<()>().await,
            }
            assert_eq!(c.underlying_symbol, "AAPL");
            assert_eq!(c.right, Some(dataprovider::OptionKind::Call));
            assert_eq!(c.strike, Some(150.0));
            assert_eq!(c.multiplier, 100.0);
            Ok(gateway::routing::BrokerRoute {
                broker_symbol: format!("B-{}", c.canonical_symbol),
                broker_exchange: Some("SMART".into()),
                native_id: Some(format!("N-{}", c.canonical_symbol)),
            })
        }
    }

    /// An option contract listed by its own market, with no broker rows.
    async fn listed_option(pool: &sqlx::PgPool) -> i64 {
        let id = g_instrument(pool, "LR").await;
        let venue = format!("MKT{}", &Uuid::new_v4().simple().to_string()[..8]);
        sqlx::query("INSERT INTO venue (code, name) VALUES ($1, 'Test market')").bind(&venue).execute(pool).await.unwrap();
        sqlx::query("INSERT INTO derivative_market (venue, kind, label, underlying_asset_classes, identity_scheme) VALUES ($1, 'options', 'Test Options Exchange', '{EQUITY}', 'occ')")
            .bind(&venue).execute(pool).await.unwrap();
        sqlx::query("UPDATE instrument SET venue = $2, instrument_class = 'OPTION', contract_size = 100 WHERE id = $1")
            .bind(id).bind(&venue).execute(pool).await.unwrap();
        sqlx::query("INSERT INTO instrument_derivative (instrument_id, underlying_symbol, option_kind, strike_price, expiry_date) VALUES ($1, 'AAPL', 'CALL', 150, '2027-01-15')")
            .bind(id).execute(pool).await.unwrap();
        id
    }

    fn fake_routing(code: &'static str) -> Arc<FakeRouting> {
        fake_routing_that(code, Behaviour::Resolves)
    }

    fn fake_routing_that(code: &'static str, behaviour: Behaviour) -> Arc<FakeRouting> {
        Arc::new(FakeRouting { code, calls: std::sync::atomic::AtomicUsize::new(0), behaviour })
    }

    async fn route_rows(pool: &sqlx::PgPool, instrument: i64) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM broker_instrument WHERE instrument_id = $1").bind(instrument).fetch_one(pool).await.unwrap()
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn lazy_route_resolves_or_refuses() {
        let pool = crate::authz_schema_tests::migrated_db().await;
        let state = test_support::state(pool.clone());
        let inst = listed_option(&pool).await;
        let trading = fake_routing("GTA");
        state.contract_routes().set(trading.clone());

        // A broker that trades the market gets its row from the routing.
        ensure_route(&state, inst, "GTA").await.unwrap();
        let row: (String, Option<String>, Option<String>, bool) = sqlx::query_as(
            "SELECT broker_symbol, broker_exchange, native_id, is_tradeable FROM broker_instrument WHERE instrument_id = $1 AND broker_code = 'GTA'",
        )
        .bind(inst).fetch_one(&pool).await.unwrap();
        assert!(row.0.starts_with("B-") && row.1.as_deref() == Some("SMART") && row.2.as_deref().is_some_and(|n| n.starts_with("N-")) && row.3);

        // A broker with no routing cannot trade it, and gets no row.
        let e = ensure_route(&state, inst, "GTB").await.unwrap_err();
        assert_eq!((e.status, e.message.as_str()), (StatusCode::UNPROCESSABLE_ENTITY, "GTB cannot trade Test Options Exchange"));

        // Nor can a broker whose routing does not trade the kind.
        sqlx::query("UPDATE instrument SET instrument_class = 'FUTURE' WHERE id = $1").bind(inst).execute(&pool).await.unwrap();
        state.contract_routes().set(fake_routing("GTC"));
        // The market lists no futures here, so the message falls back to the venue code.
        let venue: String = sqlx::query_scalar("SELECT venue FROM instrument WHERE id = $1").bind(inst).fetch_one(&pool).await.unwrap();
        let e = ensure_route(&state, inst, "GTC").await.unwrap_err();
        assert_eq!((e.status, e.message), (StatusCode::UNPROCESSABLE_ENTITY, format!("GTC cannot trade {venue}")));
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM broker_instrument WHERE instrument_id = $1 AND broker_code <> 'GTA'")
            .bind(inst).fetch_one(&pool).await.unwrap();
        assert_eq!(rows, 0);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn existing_route_is_not_reresolved() {
        let pool = crate::authz_schema_tests::migrated_db().await;
        let state = test_support::state(pool.clone());
        let inst = listed_option(&pool).await;
        let routing = fake_routing("GTA");
        state.contract_routes().set(routing.clone());
        g_list(&pool, inst, "GTA").await;
        ensure_route(&state, inst, "GTA").await.unwrap();
        assert_eq!(routing.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        let symbol: String = sqlx::query_scalar("SELECT broker_symbol FROM broker_instrument WHERE instrument_id = $1").bind(inst).fetch_one(&pool).await.unwrap();
        assert_eq!(symbol, "GT");
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn submit_resolves_a_missing_route() {
        let pool = crate::authz_schema_tests::migrated_db().await;
        let state = test_support::state(pool.clone());
        let pf = crate::groups_api::tests::portfolio(&pool).await;
        let me = g_trader(&pool, pf).await;
        let inst = listed_option(&pool).await;
        let a = g_connection(&pool, "GTA").await;
        state.contract_routes().set(fake_routing("GTA"));
        grant_venues(&pool, pf, &[&a]).await;
        g_defaults(&pool, &[crate::access_grants::GrantKey::Orders, crate::access_grants::GrantKey::Options]).await;
        // No broker lists the contract yet, so the venue is chosen explicitly.
        let account: Uuid = sqlx::query_scalar("SELECT id FROM account WHERE portfolio_id = $1").bind(pf).fetch_one(&pool).await.unwrap();
        let mut req = g_request(pf, inst);
        req.account_id = Some(account.to_string());
        req.time_in_force = TimeInForce::Day;
        let r = submit(&state, &me, req, Origin::Api).await;
        assert!(r.as_ref().map_or_else(|e| !e.message.contains("no tradeable mapping"), |_| true), "{r:?}");
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM broker_instrument WHERE instrument_id = $1 AND broker_code = 'GTA'")
            .bind(inst).fetch_one(&pool).await.unwrap();
        assert_eq!(rows, 1);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn submit_without_account_routes_a_never_routed_contract() {
        let pool = crate::authz_schema_tests::migrated_db().await;
        let state = test_support::state(pool.clone());
        let me_pf = crate::groups_api::tests::portfolio(&pool).await;
        let me = g_trader(&pool, me_pf).await;
        let inst = listed_option(&pool).await;
        let a = g_connection(&pool, "GTA").await;
        grant_venues(&pool, me_pf, &[&a]).await;
        g_defaults(&pool, &[crate::access_grants::GrantKey::Orders, crate::access_grants::GrantKey::Options]).await;
        let request = || {
            let mut req = g_request(me_pf, inst);
            req.time_in_force = TimeInForce::Day;
            req
        };
        // No broker can route the contract: the venue is not offered.
        let e = submit(&state, &me, request(), Origin::Api).await.unwrap_err();
        assert_eq!(e.message, "venue not granted to this portfolio");
        // Once the granted broker can route its market, the order proceeds.
        state.contract_routes().set(fake_routing("GTA"));
        let r = submit(&state, &me, request(), Origin::Api).await;
        assert!(r.as_ref().map_or_else(|e| !e.message.contains("venue") && !e.message.contains("no tradeable mapping"), |_| true), "{r:?}");
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM broker_instrument WHERE instrument_id = $1 AND broker_code = 'GTA'")
            .bind(inst).fetch_one(&pool).await.unwrap();
        assert_eq!(rows, 1);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn an_unauthorised_order_does_not_resolve_a_route() {
        let pool = crate::authz_schema_tests::migrated_db().await;
        let state = test_support::state(pool.clone());
        let pf = crate::groups_api::tests::portfolio(&pool).await;
        let (stranger, code) = crate::handlers::tests::seed_principal(&pool, "gs").await;
        let me = AuthContext::machine(stranger, code);
        let inst = listed_option(&pool).await;
        let a = g_connection(&pool, "GTA").await;
        let routing = fake_routing("GTA");
        state.contract_routes().set(routing.clone());
        grant_venues(&pool, pf, &[&a]).await;
        g_defaults(&pool, &[crate::access_grants::GrantKey::Orders, crate::access_grants::GrantKey::Options]).await;
        let mut req = g_request(pf, inst);
        req.time_in_force = TimeInForce::Day;
        let e = submit(&state, &me, req, Origin::Api).await.unwrap_err();
        assert_eq!(e.status, StatusCode::FORBIDDEN, "{}", e.message);
        assert_eq!(route_rows(&pool, inst).await, 0);
        assert_eq!(routing.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_symbol_mapped_to_another_instrument_is_a_conflict() {
        let pool = crate::authz_schema_tests::migrated_db().await;
        let state = test_support::state(pool.clone());
        let inst = listed_option(&pool).await;
        let other = g_instrument(&pool, "OTHER").await;
        let symbol: String = sqlx::query_scalar("SELECT 'B-' || symbol FROM instrument WHERE id = $1").bind(inst).fetch_one(&pool).await.unwrap();
        sqlx::query("INSERT INTO broker_instrument (instrument_id, broker_code, broker_symbol, broker_exchange, is_tradeable) VALUES ($1, 'GTA', $2, 'SMART', true)")
            .bind(other).bind(&symbol).execute(&pool).await.unwrap();
        state.contract_routes().set(fake_routing("GTA"));
        let e = ensure_route(&state, inst, "GTA").await.unwrap_err();
        assert_eq!((e.status, e.message), (StatusCode::CONFLICT, format!("GTA already maps {symbol} to another instrument")));
        assert_eq!(route_rows(&pool, inst).await, 0);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_failing_or_slow_broker_is_a_bad_gateway() {
        let pool = crate::authz_schema_tests::migrated_db().await;
        let state = test_support::state(pool.clone());
        let inst = listed_option(&pool).await;
        let symbol: String = sqlx::query_scalar("SELECT symbol FROM instrument WHERE id = $1").bind(inst).fetch_one(&pool).await.unwrap();
        state.contract_routes().set(fake_routing_that("GTA", Behaviour::Fails));
        let e = ensure_route(&state, inst, "GTA").await.unwrap_err();
        assert_eq!((e.status, e.message), (StatusCode::BAD_GATEWAY, format!("GTA could not resolve {symbol}: no such contract")));
        state.contract_routes().set(fake_routing_that("GTB", Behaviour::Hangs));
        let e = ensure_route_within(&state, inst, "GTB", std::time::Duration::from_millis(50)).await.unwrap_err();
        assert_eq!((e.status, e.message), (StatusCode::BAD_GATEWAY, format!("GTB could not resolve {symbol}: timed out")));
        assert_eq!(route_rows(&pool, inst).await, 0);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn the_broker_that_already_routes_a_contract_is_preferred() {
        let pool = crate::authz_schema_tests::migrated_db().await;
        let state = test_support::state(pool.clone());
        let pf = crate::groups_api::tests::portfolio(&pool).await;
        let inst = listed_option(&pool).await;
        let (a, b) = (g_connection(&pool, "GTA").await, g_connection(&pool, "GTB").await);
        state.contract_routes().set(fake_routing("GTA"));
        state.contract_routes().set(fake_routing("GTB"));
        grant_venues(&pool, pf, &[&a, &b]).await;
        let grants = vec![
            crate::grants::Grant::Venue { connection: a.clone(), account_ref: None },
            crate::grants::Grant::Venue { connection: b.clone(), account_ref: None },
        ];
        // Two brokers could route it and neither has: the user must choose.
        let e = granted_account(&pool, state.contract_routes(), pf, inst, None, &grants).await.unwrap_err();
        assert_eq!(e.message, "choose a venue");
        // GTB already holds a row: it is the venue.
        g_list(&pool, inst, "GTB").await;
        let chosen = granted_account(&pool, state.contract_routes(), pf, inst, None, &grants).await.unwrap();
        let broker: String = sqlx::query_scalar("SELECT bc.broker_code FROM account a JOIN broker_connection bc ON bc.code = a.broker_connection_code WHERE a.id = $1")
            .bind(chosen).fetch_one(&pool).await.unwrap();
        assert_eq!(broker, "GTB");
    }

    /// Venue grants for IBKR-family connections, which carry an account ref.
    pub(crate) async fn grant_ibkr(pool: &sqlx::PgPool, pf: Uuid, conns: &[&str]) {
        let grants = conns.iter().map(|c| crate::grants::Grant::Venue { connection: c.to_string(), account_ref: Some("U1".into()) }).collect();
        let mut tx = pool.begin().await.unwrap();
        crate::grants::store::set_for_portfolio(&mut tx, &crate::groups_api::tests::admin(), pf, grants).await.unwrap();
        tx.commit().await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn stop_on_unsupported_venue_is_422_and_leaves_no_order() {
        let pool = crate::authz_schema_tests::migrated_db().await;
        let state = test_support::state(pool.clone());
        let pf = crate::groups_api::tests::portfolio(&pool).await;
        let me = g_trader(&pool, pf).await;
        let inst = g_instrument(&pool, "GSTOP").await;
        let conn = g_connection(&pool, "BYBIT").await;
        g_list(&pool, inst, "BYBIT").await;
        grant_venues(&pool, pf, &[&conn]).await;
        g_defaults(&pool, &[crate::access_grants::GrantKey::Orders]).await;
        // A plain stop is synthetic here. Only the stop-limit has no path.
        for (order_type, limit) in [("stop_limit", Some(95.0))] {
            let req: SubmitOrderRequest = serde_json::from_value(serde_json::json!({
                "order_id": Uuid::new_v4().to_string(),
                "client_order_id": "stop",
                "portfolio_id": pf.to_string(),
                "instrument_id": inst.to_string(),
                "side": "sell",
                "order_type": order_type,
                "time_in_force": "gtc",
                "stop_price": 100.0,
                "limit_price": limit,
                "quantity": 1.0,
            }))
            .unwrap();
            let e = submit(&state, &me, req, Origin::Api).await.unwrap_err();
            assert_eq!((e.status, e.message.as_str()), (StatusCode::UNPROCESSABLE_ENTITY, format!("BYBIT does not hold {} orders", order_type.replace('_', "-")).as_str()));
        }
        assert!(g_order_conn(&pool, pf).await.is_empty());
        let events: i64 = sqlx::query_scalar("SELECT count(*) FROM order_event")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(events, 0);
    }

    /// A venue that counts the orders it gets.
    #[derive(Default)]
    pub(crate) struct CountingVenue(pub(crate) std::sync::atomic::AtomicUsize, pub(crate) std::sync::Mutex<Vec<String>>);

    #[async_trait::async_trait]
    impl gateway::adapter::BrokerAdapter for CountingVenue {
        async fn submit_order(&self, req: &BrokerOrderRequest) -> Result<gateway::adapter::BrokerOrderResponse, BrokerError> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.1.lock().unwrap().push(req.order_type.clone());
            Ok(gateway::adapter::BrokerOrderResponse { external_order_id: "v-1".into() })
        }
        async fn cancel_order(&self, _: &str, _: &str) -> Result<(), BrokerError> {
            self.0.fetch_add(100, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    /// A trader on a BYBIT portfolio (BYBIT holds no stop, so a stop there is synthetic).
    pub(crate) async fn synthetic_world(suffix: &str) -> (AppState, AuthContext, Uuid, i64, Arc<CountingVenue>) {
        let pool = crate::authz_schema_tests::migrated_db().await;
        let state = test_support::state(pool.clone());
        let pf = crate::groups_api::tests::portfolio(&pool).await;
        let me = g_trader(&pool, pf).await;
        let inst = g_instrument(&pool, suffix).await;
        let conn = g_connection(&pool, "BYBIT").await;
        g_list(&pool, inst, "BYBIT").await;
        grant_venues(&pool, pf, &[&conn]).await;
        g_defaults(&pool, &[crate::access_grants::GrantKey::Orders]).await;
        let venue = Arc::new(CountingVenue::default());
        let mut registry = gateway::adapter::BrokerRegistry::new();
        registry.register("BYBIT", "PAPER", venue.clone());
        state.swap_registry(registry);
        (state, me, pf, inst, venue)
    }

    pub(crate) fn stop_request(pf: Uuid, inst: i64, extra: serde_json::Value) -> SubmitOrderRequest {
        let mut body = serde_json::json!({
            "order_id": Uuid::new_v4().to_string(),
            "client_order_id": "synthetic",
            "portfolio_id": pf.to_string(),
            "instrument_id": inst.to_string(),
            "side": "sell",
            "order_type": "stop",
            "time_in_force": "gtc",
            "stop_price": 100.0,
            "quantity": 1.0,
        });
        body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        serde_json::from_value(body).unwrap()
    }

    type StopRow = (String, bool, Option<String>, Option<chrono::DateTime<Utc>>);

    async fn stop_row(pool: &sqlx::PgPool, order_id: &str) -> StopRow {
        sqlx::query_as("SELECT status, synthetic, external_order_id, armed_at FROM order_state WHERE order_id = $1::uuid")
            .bind(order_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn synthetic_stop_is_stored_armed_and_never_routed() {
        let (state, me, pf, inst, venue) = synthetic_world("SYN1").await;
        let req = stop_request(pf, inst, serde_json::json!({}));
        let id = req.order_id.clone();
        submit(&state, &me, req, Origin::Api).await.unwrap();
        let (status, synthetic, external, armed_at) = stop_row(state.pool(), &id).await;
        assert_eq!((status.as_str(), synthetic, external), ("armed", true, None));
        assert!(armed_at.is_some());
        assert_eq!(venue.0.load(std::sync::atomic::Ordering::SeqCst), 0);
        let kinds: Vec<String> = sqlx::query_scalar("SELECT event_type FROM order_event WHERE order_id = $1::uuid ORDER BY version")
            .bind(&id)
            .fetch_all(state.pool())
            .await
            .unwrap();
        assert_eq!(kinds, ["order_submitted", "stop_armed"]);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_trailing_stop_is_stored_armed_with_its_trail() {
        let (state, me, pf, inst, venue) = synthetic_world("SYN2").await;
        state.marks().set_at(inst, 99.0, 101.0, Utc::now());
        let req = stop_request(pf, inst, serde_json::json!({"order_type": "trailing_stop", "stop_price": null, "trail_percent": 2.5}));
        let id = req.order_id.clone();
        submit(&state, &me, req, Origin::Api).await.unwrap();
        let row: (String, Option<f64>, Option<f64>) =
            sqlx::query_as("SELECT status, trail_percent::float8, trail_amount::float8 FROM order_state WHERE order_id = $1::uuid")
                .bind(&id)
                .fetch_one(state.pool())
                .await
                .unwrap();
        assert_eq!(row, ("armed".to_string(), Some(2.5), None));
        assert_eq!(venue.0.load(std::sync::atomic::Ordering::SeqCst), 0);
        // Both distances at once: refused, nothing stored.
        let both = stop_request(pf, inst, serde_json::json!({"order_type": "trailing_stop", "stop_price": null, "trail_percent": 2.5, "trail_amount": 1.0}));
        let both_id = both.order_id.clone();
        assert_eq!(submit(&state, &me, both, Origin::Api).await.unwrap_err().status, StatusCode::BAD_REQUEST);
        let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM order_state WHERE order_id = $1::uuid").bind(&both_id).fetch_one(state.pool()).await.unwrap();
        assert_eq!(stored, 0);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_synthetic_stop_needs_gtc() {
        let (state, me, pf, inst, _) = synthetic_world("SYN3").await;
        let req = stop_request(pf, inst, serde_json::json!({"time_in_force": "day"}));
        let id = req.order_id.clone();
        let e = submit(&state, &me, req, Origin::Api).await.unwrap_err();
        assert_eq!(e.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", e.message);
        let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM order_state WHERE order_id = $1::uuid").bind(&id).fetch_one(state.pool()).await.unwrap();
        assert_eq!(stored, 0);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn synthetic_stop_runs_risk_at_placement() {
        let (state, me, pf, inst, venue) = synthetic_world("SYN4").await;
        crate::risk_kill::tighten(&state, pf, risk::TradingState::Halted, "pm").await.unwrap();
        let req = stop_request(pf, inst, serde_json::json!({}));
        let id = req.order_id.clone();
        let e = submit(&state, &me, req, Origin::Api).await.unwrap_err();
        assert_eq!(e.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", e.message);
        let (status, synthetic, ..) = stop_row(state.pool(), &id).await;
        assert_eq!((status.as_str(), synthetic), ("rejected", false));
        let armed: i64 = sqlx::query_scalar("SELECT count(*) FROM order_state WHERE status = 'armed'").fetch_one(state.pool()).await.unwrap();
        assert_eq!(armed, 0);
        assert_eq!(venue.0.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn an_armed_stop_counts_as_an_open_order_for_the_cap() {
        let (state, me, pf, inst, _) = synthetic_world("SYN5").await;
        sqlx::query("INSERT INTO portfolio_limit (portfolio_id, max_open_orders) VALUES ($1, 1)")
            .bind(pf)
            .execute(state.pool())
            .await
            .unwrap();
        submit(&state, &me, stop_request(pf, inst, serde_json::json!({})), Origin::Api).await.unwrap();
        let e = submit(&state, &me, stop_request(pf, inst, serde_json::json!({})), Origin::Api).await.unwrap_err();
        assert_eq!(e.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", e.message);
        assert!(e.message.contains("open orders") || e.message.contains("max_open"), "{}", e.message);
    }

    fn trailing_cmd(order_type: OrderType) -> SubmitOrder {
        crate::domain::orders::fixtures::OrderTestData::new("o-t").submit(crate::domain::orders::state::OrderSide::Sell, order_type, TimeInForce::Gtc, None, 1.0)
    }

    #[test]
    fn a_trailing_stop_is_valued_at_a_fresh_mark_or_refused() {
        let marks = crate::marks::MarkStore::new();
        let cmd = trailing_cmd(OrderType::TrailingStop);
        let no_mark = trailing_price(&marks, &cmd, 7, false).unwrap_err();
        assert_eq!(no_mark.code, "no_reference_price");
        assert_eq!(trailing_price(&marks, &cmd, 7, true).unwrap(), None);
        marks.set_at(7, 99.0, 101.0, Utc::now());
        assert_eq!(trailing_price(&marks, &cmd, 7, false).unwrap(), Some(100.0));
        marks.set_at(7, 99.0, 101.0, Utc::now() - chrono::Duration::seconds(60));
        assert!(trailing_price(&marks, &cmd, 7, false).is_err());
        assert_eq!(trailing_price(&marks, &trailing_cmd(OrderType::Market), 7, false).unwrap(), None);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_trailing_stop_without_a_fresh_mark_is_refused_and_with_one_is_armed() {
        let (state, me, pf, inst, _) = synthetic_world("SYN7").await;
        let body = serde_json::json!({"order_type": "trailing_stop", "stop_price": null, "trail_percent": 2.5});
        let req = stop_request(pf, inst, body.clone());
        let id = req.order_id.clone();
        let e = submit(&state, &me, req, Origin::Api).await.unwrap_err();
        assert!(e.message.contains("no_reference_price"), "{}", e.message);
        let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM order_state WHERE status = 'armed'").fetch_one(state.pool()).await.unwrap();
        assert_eq!(stored, 0, "{id}");
        state.marks().set_at(inst, 99.0, 101.0, Utc::now());
        let req = stop_request(pf, inst, body);
        let id = req.order_id.clone();
        submit(&state, &me, req, Origin::Api).await.unwrap();
        assert_eq!(stop_row(state.pool(), &id).await.0, "armed");
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn cancel_armed_stop_is_local() {
        let (state, me, pf, inst, venue) = synthetic_world("SYN6").await;
        let req = stop_request(pf, inst, serde_json::json!({}));
        let id = req.order_id.clone();
        submit(&state, &me, req, Origin::Api).await.unwrap();
        let outcome = cancel(&state, &me, Uuid::parse_str(&id).unwrap(), Some("changed my mind".into())).await.unwrap();
        assert!(matches!(outcome, CancelOutcome::Canceled));
        let (status, ..) = stop_row(state.pool(), &id).await;
        assert_eq!(status, "canceled");
        assert_eq!(venue.0.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// A venue that refuses every order, as Binance does when a stop would trigger at once.
    struct TriggersAtOnce;

    #[async_trait::async_trait]
    impl gateway::adapter::BrokerAdapter for TriggersAtOnce {
        async fn submit_order(&self, _: &BrokerOrderRequest) -> Result<gateway::adapter::BrokerOrderResponse, BrokerError> {
            Err(BrokerError::BrokerRejected("Order would immediately trigger".into()))
        }
        async fn cancel_order(&self, _: &str, _: &str) -> Result<(), BrokerError> {
            Ok(())
        }
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_venue_stop_reject_books_a_reject() {
        let pool = crate::authz_schema_tests::migrated_db().await;
        let (engine, engine_rx) = gateway::contract::EngineHandle::new();
        tokio::spawn(crate::order_engine::run(engine_rx, pool.clone(), crate::event_bus::EventBus::new()));
        let state = test_support::state_with_engine(pool.clone(), engine);
        let pf = crate::groups_api::tests::portfolio(&pool).await;
        let me = g_trader(&pool, pf).await;
        let inst = g_instrument(&pool, "GSTOPR").await;
        let conn = g_connection(&pool, "BINANCE").await;
        g_list(&pool, inst, "BINANCE").await;
        grant_venues(&pool, pf, &[&conn]).await;
        g_defaults(&pool, &[crate::access_grants::GrantKey::Orders]).await;
        let mut registry = gateway::adapter::BrokerRegistry::new();
        registry.register("BINANCE", "PAPER", std::sync::Arc::new(TriggersAtOnce));
        state.swap_registry(registry);
        let req: SubmitOrderRequest = serde_json::from_value(serde_json::json!({
            "order_id": Uuid::new_v4().to_string(),
            "client_order_id": "stop",
            "portfolio_id": pf.to_string(),
            "instrument_id": inst.to_string(),
            "side": "sell",
            "order_type": "stop_limit",
            "time_in_force": "gtc",
            "stop_price": 100.0,
            "limit_price": 99.0,
            "quantity": 1.0,
        }))
        .unwrap();
        let e = submit(&state, &me, req, Origin::Api).await.unwrap_err();
        assert_eq!(e.status, StatusCode::BAD_GATEWAY, "{}", e.message);
        assert!(e.message.contains("Order would immediately trigger"), "{}", e.message);
        // The engine books the reject on its own task.
        let mut rows: Vec<(Uuid, String, Option<String>)> = Vec::new();
        for _ in 0..50 {
            rows = sqlx::query_as("SELECT order_id, status, external_order_id FROM order_state WHERE portfolio_id = $1")
                .bind(pf)
                .fetch_all(&pool)
                .await
                .unwrap();
            if rows.iter().all(|r| r.1 == "rejected") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].1.as_str(), rows[0].2.as_deref()), ("rejected", None));
        let payload: serde_json::Value =
            sqlx::query_scalar("SELECT payload_json FROM order_event WHERE order_id = $1 AND event_type = 'order_rejected'")
                .bind(rows[0].0)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(payload.to_string().contains("Order would immediately trigger"), "{payload}");
        let open: i64 = sqlx::query_scalar("SELECT count(*) FROM order_state WHERE portfolio_id = $1 AND status IN ('submitted', 'routed', 'partially_filled', 'pending_approval')")
            .bind(pf)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(open, 0);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn fix_ibkr_refuses_a_future() {
        let pool = crate::authz_schema_tests::migrated_db().await;
        let state = test_support::state(pool.clone());
        let pf = crate::groups_api::tests::portfolio(&pool).await;
        let me = g_trader(&pool, pf).await;
        let fut = g_instrument(&pool, "GF").await;
        sqlx::query("UPDATE instrument SET instrument_class = 'FUTURE' WHERE id = $1").bind(fut).execute(&pool).await.unwrap();
        let fix = g_connection(&pool, "IBKR").await;
        g_list(&pool, fut, "IBKR").await;
        grant_ibkr(&pool, pf, &[&fix]).await;
        g_defaults(&pool, &[crate::access_grants::GrantKey::Orders]).await;
        let e = submit(&state, &me, g_request(pf, fut), Origin::Api).await.unwrap_err();
        assert_eq!((e.status, e.message.as_str()), (StatusCode::UNPROCESSABLE_ENTITY, "IBKR cannot trade FUTURE instruments"));
        assert!(g_order_conn(&pool, pf).await.is_empty());
        // the same instrument on IBKR_TWS passes the gate
        let tws = g_connection(&pool, "IBKR_TWS").await;
        g_list(&pool, fut, "IBKR_TWS").await;
        grant_ibkr(&pool, pf, &[&fix, &tws]).await;
        let r = submit(&state, &me, g_request(pf, fut), Origin::Api).await;
        assert!(r.as_ref().map_or_else(|e| !e.message.contains("cannot trade"), |_| true), "{r:?}");
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn submit_routes_to_single_venue() {
        let pool = crate::authz_schema_tests::migrated_db().await;
        let state = test_support::state(pool.clone());
        let pf = crate::groups_api::tests::portfolio(&pool).await;
        let me = g_trader(&pool, pf).await;
        let inst = g_instrument(&pool, "GA").await;
        let (a, b) = (g_connection(&pool, "GTA").await, g_connection(&pool, "GTB").await);
        g_list(&pool, inst, "GTA").await;
        // b is granted but does not list the instrument
        grant_venues(&pool, pf, &[&a, &b]).await;
        let r = submit(&state, &me, g_request(pf, inst), Origin::Api).await;
        if let Err(e) = &r {
            assert!(!e.message.contains("venue"), "{}", e.message);
        }
        assert_eq!(g_order_conn(&pool, pf).await, vec![a]);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn submit_with_two_venues_needs_choice() {
        let pool = crate::authz_schema_tests::migrated_db().await;
        let state = test_support::state(pool.clone());
        let pf = crate::groups_api::tests::portfolio(&pool).await;
        let me = g_trader(&pool, pf).await;
        let inst = g_instrument(&pool, "GB").await;
        let (a, b) = (g_connection(&pool, "GTA").await, g_connection(&pool, "GTB").await);
        g_list(&pool, inst, "GTA").await;
        g_list(&pool, inst, "GTB").await;
        grant_venues(&pool, pf, &[&a, &b]).await;
        let e = submit(&state, &me, g_request(pf, inst), Origin::Api).await.unwrap_err();
        assert_eq!((e.status, e.message.as_str()), (StatusCode::UNPROCESSABLE_ENTITY, "choose a venue"));
        // naming one of them routes there
        let acct: Uuid = sqlx::query_scalar("SELECT id FROM account WHERE portfolio_id = $1 AND broker_connection_code = $2")
            .bind(pf).bind(&b).fetch_one(&pool).await.unwrap();
        let mut req = g_request(pf, inst);
        req.account_id = Some(acct.to_string());
        let _ = submit(&state, &me, req, Origin::Api).await;
        assert_eq!(g_order_conn(&pool, pf).await, vec![b]);
        // an account outside the portfolio's grants is refused
        let mut req = g_request(pf, inst);
        req.account_id = Some(Uuid::new_v4().to_string());
        let e = submit(&state, &me, req, Origin::Api).await.unwrap_err();
        assert_eq!((e.status, e.message.as_str()), (StatusCode::UNPROCESSABLE_ENTITY, "venue not granted to this portfolio"));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn revoked_venue_refuses_submit_but_keeps_history() {
        let pool = crate::authz_schema_tests::migrated_db().await;
        let state = test_support::state(pool.clone());
        let pf = crate::groups_api::tests::portfolio(&pool).await;
        let me = g_trader(&pool, pf).await;
        let inst = g_instrument(&pool, "GC").await;
        let a = g_connection(&pool, "GTA").await;
        g_list(&pool, inst, "GTA").await;
        grant_venues(&pool, pf, &[&a]).await;
        let r = submit(&state, &me, g_request(pf, inst), Origin::Api).await;
        assert!(r.is_err_and(|e| !e.message.contains("venue")));
        assert_eq!(g_order_conn(&pool, pf).await, vec![a.clone()]);
        grant_venues(&pool, pf, &[]).await;
        let e = submit(&state, &me, g_request(pf, inst), Origin::Api).await.unwrap_err();
        assert_eq!((e.status, e.message.as_str()), (StatusCode::UNPROCESSABLE_ENTITY, "venue not granted to this portfolio"));
        assert_eq!(g_order_conn(&pool, pf).await, vec![a], "the earlier order stays");
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn venues_lists_only_granted() {
        use axum::extract::{Extension, Path, Query, State};
        let pool = crate::authz_schema_tests::migrated_db().await;
        let state = test_support::state(pool.clone());
        let pf = crate::groups_api::tests::portfolio(&pool).await;
        let inst = g_instrument(&pool, "GD").await;
        let (a, b) = (g_connection(&pool, "GTA").await, g_connection(&pool, "GTB").await);
        g_list(&pool, inst, "GTA").await;
        g_list(&pool, inst, "GTB").await;
        grant_venues(&pool, pf, &[&a]).await;
        let viewer = g_trader(&pool, pf).await;
        let list = |st: AppState| crate::handlers::get_portfolio_venues(
            State(st), Extension(viewer.clone()), Path(pf),
            Query(crate::handlers::VenuesQuery { instrument_id: inst.to_string() }),
        );
        let v = list(state.clone()).await.unwrap().0;
        assert_eq!(v.iter().map(|o| o.broker_connection_code.clone().unwrap()).collect::<Vec<_>>(), vec![a.clone()]);
        assert!(v[0].eligible && v[0].account_id.is_some());
        let _ = b;
        grant_venues(&pool, pf, &[]).await;
        assert!(list(state).await.unwrap().0.is_empty());
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn venues_lists_brokers_that_can_route_an_unmapped_contract() {
        use axum::extract::{Extension, Path, Query, State};
        let pool = crate::authz_schema_tests::migrated_db().await;
        let state = test_support::state(pool.clone());
        let pf = crate::groups_api::tests::portfolio(&pool).await;
        let inst = listed_option(&pool).await;
        let (a, b) = (g_connection(&pool, "GTA").await, g_connection(&pool, "GTB").await);
        state.contract_routes().set(fake_routing("GTA"));
        state.contract_routes().set(fake_routing("GTB"));
        grant_venues(&pool, pf, &[&a, &b]).await;
        let viewer = g_trader(&pool, pf).await;
        let list = |st: AppState| crate::handlers::get_portfolio_venues(
            State(st), Extension(viewer.clone()), Path(pf),
            Query(crate::handlers::VenuesQuery { instrument_id: inst.to_string() }),
        );
        // No broker has a row yet; both can route the market, so both are offered
        // (and submit, without a venue, says "choose a venue").
        let v = list(state.clone()).await.unwrap().0;
        let mut conns: Vec<String> = v.iter().map(|o| o.broker_connection_code.clone().unwrap()).collect();
        conns.sort();
        let mut want = vec![a.clone(), b.clone()];
        want.sort();
        assert_eq!(conns, want);
        assert!(v.iter().all(|o| o.eligible && o.account_id.is_some()), "{:?}", v.iter().map(|o| &o.reason).collect::<Vec<_>>());
        // Once GTB routes it, GTB alone is the venue, as for submit.
        g_list(&pool, inst, "GTB").await;
        let v = list(state.clone()).await.unwrap().0;
        assert_eq!(v.iter().map(|o| o.broker_connection_code.clone().unwrap()).collect::<Vec<_>>(), vec![b.clone()]);
        // A broker that cannot route the market is not offered.
        let other = listed_option(&pool).await;
        let st = test_support::state(pool.clone());
        let v = crate::handlers::get_portfolio_venues(
            State(st), Extension(viewer.clone()), Path(pf),
            Query(crate::handlers::VenuesQuery { instrument_id: other.to_string() }),
        ).await.unwrap().0;
        assert!(v.is_empty());
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_pre_existing_account_is_adopted_by_the_grant() {
        let pool = crate::authz_schema_tests::migrated_db().await;
        let state = test_support::state(pool.clone());
        let pf = crate::groups_api::tests::portfolio(&pool).await;
        let me = g_trader(&pool, pf).await;
        let inst = g_instrument(&pool, "GE").await;
        let a = g_connection(&pool, "GTA").await;
        g_list(&pool, inst, "GTA").await;
        // an admin-created account on the connection, before any grant
        let old = Uuid::new_v4();
        sqlx::query("INSERT INTO account (id, code, broker_connection_code, external_account_ref, status, portfolio_id) VALUES ($1, $2, $3, 'X', 'ACTIVE', $4)")
            .bind(old).bind(format!("old-{old}")).bind(&a).bind(pf).execute(&pool).await.unwrap();
        let e = submit(&state, &me, g_request(pf, inst), Origin::Api).await.unwrap_err();
        assert_eq!(e.message, "venue not granted to this portfolio", "an account alone is not a grant");
        grant_venues(&pool, pf, &[&a]).await;
        let r = submit(&state, &me, g_request(pf, inst), Origin::Api).await;
        assert!(r.is_err_and(|e| !e.message.contains("venue")));
        let routed: Uuid = sqlx::query_scalar("SELECT account_id FROM order_state WHERE portfolio_id = $1").bind(pf).fetch_one(&pool).await.unwrap();
        assert_eq!(routed, old, "the one account on the connection is the grant's");
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_strategy_order_skips_grants() {
        let pool = crate::authz_schema_tests::migrated_db().await;
        let state = test_support::state(pool.clone());
        let code = test_support::seed_strategy(&pool).await;
        let (pf, service): (Uuid, Uuid) = sqlx::query_as("SELECT portfolio_id, principal_id FROM strategy WHERE code = $1")
            .bind(&code).fetch_one(&pool).await.unwrap();
        let account = test_support::seed_account(&pool, pf).await;
        let conn: String = sqlx::query_scalar("SELECT broker_connection_code FROM account WHERE id = $1").bind(account).fetch_one(&pool).await.unwrap();
        let inst = g_instrument(&pool, "GS").await;
        sqlx::query("INSERT INTO broker_instrument (instrument_id, broker_code, broker_symbol, is_tradeable) VALUES ($1, $2, 'SSYM', true)")
            .bind(inst).bind(&conn).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO strategy_connection (strategy_code, broker_code, account_id) VALUES ($1, $2, $3)")
            .bind(&code).bind(&conn).bind(account).execute(&pool).await.unwrap();
        state.strategies().reload(&pool).await.unwrap();
        // no venue grant at all on the strategy's portfolio
        assert!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM trading_grant WHERE subject_id = $1").bind(pf).fetch_one(&pool).await.unwrap() == 0);
        let auth = AuthContext::machine(service, "svc".into());
        let r = submit(&state, &auth, request(pf, "SSYM", &conn), Origin::Api).await;
        assert!(r.as_ref().is_err_and(|e| !e.message.contains("venue")), "{r:?}");
        assert_eq!(g_order_conn(&pool, pf).await, vec![conn]);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_closed_portfolio_refuses_new_orders_but_not_a_flatten() {
        use crate::access_grants::GrantKey;
        let pool = crate::authz_schema_tests::migrated_db().await;
        let state = test_support::state(pool.clone());
        let pf = crate::groups_api::tests::portfolio(&pool).await;
        let trader = g_trader(&pool, pf).await;
        let inst = g_instrument(&pool, "GC").await;
        let a = g_connection(&pool, "GCA").await;
        g_list(&pool, inst, "GCA").await;
        grant_venues(&pool, pf, &[&a]).await;
        g_defaults(&pool, &[GrantKey::Orders]).await;
        sqlx::query("UPDATE portfolio SET status = 'CLOSED' WHERE id = $1").bind(pf).execute(&pool).await.unwrap();
        let e = submit(&state, &trader, g_request(pf, inst), Origin::Api).await.unwrap_err();
        assert!(e.message.contains("portfolio_closed"), "{}", e.message);
        let e = submit(&state, &trader, g_request(pf, inst), Origin::Fix { cl_ord_id: "closed-1".into() }).await.unwrap_err();
        assert!(e.message.contains("portfolio_closed"), "{}", e.message);
        let f = submit(&state, &trader, g_request(pf, inst), Origin::Flatten).await.unwrap_err();
        assert!(!f.message.contains("portfolio_closed"), "{}", f.message);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_halted_person_cannot_submit_but_another_can() {
        use crate::access_grants::GrantKey;
        let pool = crate::authz_schema_tests::migrated_db().await;
        let state = test_support::state(pool.clone());
        let pf = crate::groups_api::tests::portfolio(&pool).await;
        let (halted, other) = (g_trader(&pool, pf).await, g_trader(&pool, pf).await);
        let inst = g_instrument(&pool, "GH").await;
        let a = g_connection(&pool, "GTA").await;
        g_list(&pool, inst, "GTA").await;
        grant_venues(&pool, pf, &[&a]).await;
        g_defaults(&pool, &[GrantKey::Orders]).await;
        sqlx::query("INSERT INTO principal_halt (principal_id) VALUES ($1)").bind(halted.principal_id).execute(&pool).await.unwrap();
        let e = submit(&state, &halted, g_request(pf, inst), Origin::Api).await.unwrap_err();
        assert!(e.message.contains("principal_halted"), "{}", e.message);
        let r = submit(&state, &other, g_request(pf, inst), Origin::Api).await;
        // A flatten still passes: it only reduces.
        let f = submit(&state, &halted, g_request(pf, inst), Origin::Flatten).await.unwrap_err();
        assert!(!f.message.contains("principal_halted"), "{}", f.message);
        // The order passes risk and stops later: the test registry has no broker.
        let e = r.unwrap_err();
        assert!(!e.message.contains("principal_halted") && !e.message.contains("risk check"), "{}", e.message);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_reducing_order_passes_a_reducing_portfolio_and_a_growing_one_does_not() {
        let pool = crate::authz_schema_tests::migrated_db().await;
        let state = test_support::state(pool.clone());
        let code = test_support::seed_strategy(&pool).await;
        let (pf, service): (Uuid, Uuid) = sqlx::query_as("SELECT portfolio_id, principal_id FROM strategy WHERE code = $1")
            .bind(&code).fetch_one(&pool).await.unwrap();
        let account = test_support::seed_account(&pool, pf).await;
        let conn: String = sqlx::query_scalar("SELECT broker_connection_code FROM account WHERE id = $1").bind(account).fetch_one(&pool).await.unwrap();
        let inst = g_instrument(&pool, "GF").await;
        sqlx::query("INSERT INTO broker_instrument (instrument_id, broker_code, broker_symbol, is_tradeable) VALUES ($1, $2, 'FSYM', true)")
            .bind(inst).bind(&conn).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO strategy_connection (strategy_code, broker_code, account_id) VALUES ($1, $2, $3)")
            .bind(&code).bind(&conn).bind(account).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO position (portfolio_id, instrument_id, net_qty, avg_cost, realized_pnl) VALUES ($1, $2, 5, 1, 0)")
            .bind(pf).bind(inst.to_string()).execute(&pool).await.unwrap();
        state.strategies().reload(&pool).await.unwrap();
        state.marks().set(inst, 0.9, 1.1, None, "TEST", false);
        let mut conn_tx = pool.acquire().await.unwrap();
        crate::portfolio_risk::set_state(&mut conn_tx, pf, crate::domain::orders::risk::TradingState::Reducing, Some("manual")).await.unwrap();
        drop(conn_tx);
        let auth = AuthContext::machine(service, "svc".into());

        let mut sell = request(pf, "FSYM", &conn);
        sell.side = crate::domain::orders::state::OrderSide::Sell;
        let r = submit(&state, &auth, sell, Origin::Flatten).await;
        assert!(r.as_ref().is_err_and(|e| !e.message.contains("risk check")), "{r:?}");

        let e = submit(&state, &auth, request(pf, "FSYM", &conn), Origin::Flatten).await.unwrap_err();
        assert!(e.message.contains("trading_reducing"), "{}", e.message);
    }
    // ── Compliance gate ──────────────────────────────────────────────────────

    pub(crate) async fn restrict(pool: &sqlx::PgPool, inst: i64) {
        sqlx::query("INSERT INTO restricted_instrument (instrument_id, mode) VALUES ($1, 'BLOCK') ON CONFLICT DO NOTHING")
            .bind(inst).execute(pool).await.unwrap();
    }

    async fn set_position(pool: &sqlx::PgPool, pf: Uuid, inst: i64, qty: f64) {
        sqlx::query("INSERT INTO position (portfolio_id, instrument_id, net_qty, avg_cost, realized_pnl) VALUES ($1, $2, $3, 1, 0)")
            .bind(pf).bind(inst.to_string()).bind(qty).execute(pool).await.unwrap();
    }

    pub(crate) fn buy_limit(pf: Uuid, inst: i64) -> SubmitOrderRequest {
        stop_request(pf, inst, serde_json::json!({ "side": "buy", "order_type": "limit", "limit_price": 100.0, "stop_price": null }))
    }

    pub(crate) async fn event_types(pool: &sqlx::PgPool, order_id: &str) -> Vec<String> {
        sqlx::query_scalar("SELECT event_type FROM order_event WHERE order_id = $1::uuid ORDER BY version")
            .bind(order_id).fetch_all(pool).await.unwrap()
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn every_order_path_reaches_the_compliance_gate() {
        let (state, me, pf, inst, venue) = synthetic_world("CG1").await;
        let pool = state.pool().clone();
        // A stop armed before the restriction.
        let stop = stop_request(pf, inst, serde_json::json!({}));
        let stop_id = Uuid::parse_str(&stop.order_id).unwrap();
        submit(&state, &me, stop, Origin::Api).await.unwrap();
        restrict(&pool, inst).await;

        // REST and FIX.
        for origin in [Origin::Api, Origin::Fix { cl_ord_id: "cl-1".into() }] {
            let e = submit(&state, &me, buy_limit(pf, inst), origin).await.unwrap_err();
            assert!(e.message.contains("compliance_blocked") && e.message.contains("compliance:restricted:block"), "{}", e.message);
        }

        // The stop, triggered.
        let outcome = trigger_stop(&state, stop_id, 90.0).await.unwrap();
        let TriggerOutcome::Canceled { reason } = outcome else { panic!("{outcome:?}") };
        assert!(reason.starts_with("compliance:restricted:block"), "{reason}");
        assert_eq!(venue.0.load(std::sync::atomic::Ordering::SeqCst), 0);

        // A strategy.
        let code = test_support::seed_strategy(&pool).await;
        let (spf, service): (Uuid, Uuid) = sqlx::query_as("SELECT portfolio_id, principal_id FROM strategy WHERE code = $1")
            .bind(&code).fetch_one(&pool).await.unwrap();
        let account = test_support::seed_account(&pool, spf).await;
        let conn: String = sqlx::query_scalar("SELECT broker_connection_code FROM account WHERE id = $1").bind(account).fetch_one(&pool).await.unwrap();
        sqlx::query("INSERT INTO broker_instrument (instrument_id, broker_code, broker_symbol, is_tradeable) VALUES ($1, $2, 'CSYM', true)")
            .bind(inst).bind(&conn).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO strategy_connection (strategy_code, broker_code, account_id) VALUES ($1, $2, $3)")
            .bind(&code).bind(&conn).bind(account).execute(&pool).await.unwrap();
        state.strategies().reload(&pool).await.unwrap();
        state.marks().set(inst, 0.9, 1.1, None, "TEST", false);
        let auth = AuthContext::machine(service, "svc".into());
        let e = submit(&state, &auth, request(spf, "CSYM", &conn), Origin::Api).await.unwrap_err();
        assert!(e.message.contains("compliance_blocked"), "{}", e.message);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_restricted_close_passes_and_records_no_block() {
        let (state, me, pf, inst, _) = synthetic_world("CG2").await;
        let pool = state.pool().clone();
        set_position(&pool, pf, inst, 5.0).await;
        restrict(&pool, inst).await;
        let sell = stop_request(pf, inst, serde_json::json!({ "order_type": "limit", "limit_price": 100.0, "stop_price": null, "quantity": 5.0 }));
        let id = sell.order_id.clone();
        let r = submit(&state, &me, sell, Origin::Api).await;
        assert!(r.is_ok(), "{r:?}");
        assert!(!event_types(&pool, &id).await.contains(&"order_rejected".to_string()));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn kill_flatten_passes_restriction_and_halt_with_no_hold() {
        let (state, me, pf, inst, _) = synthetic_world("CG3").await;
        let pool = state.pool().clone();
        set_position(&pool, pf, inst, 5.0).await;
        restrict(&pool, inst).await;
        sqlx::query("INSERT INTO portfolio_approval (portfolio_id, threshold_notional) VALUES ($1, 1)").bind(pf).execute(&pool).await.unwrap();
        crate::risk_kill::tighten(&state, pf, crate::domain::orders::risk::TradingState::Reducing, "pm").await.unwrap();
        let sell = stop_request(pf, inst, serde_json::json!({ "order_type": "limit", "limit_price": 100.0, "stop_price": null, "quantity": 5.0 }));
        let id = Uuid::parse_str(&sell.order_id).unwrap();
        let r = submit_kill_flatten(&state, &me, sell).await;
        assert!(r.is_ok(), "{r:?}");
        let status: String = sqlx::query_scalar("SELECT status FROM order_state WHERE order_id = $1").bind(id).fetch_one(&pool).await.unwrap();
        assert_ne!(status, "pending_approval");
        assert_ne!(status, "rejected");
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_block_is_an_order_rejected_event_with_the_rule_id() {
        let (state, me, pf, inst, _) = synthetic_world("CG4").await;
        let pool = state.pool().clone();
        sqlx::query("INSERT INTO portfolio_rule (portfolio_id, kind, value) VALUES ($1, 'NO_INSTRUMENT_CLASS', 'SPOT')").bind(pf).execute(&pool).await.unwrap();
        let req = buy_limit(pf, inst);
        let id = req.order_id.clone();
        let e = submit(&state, &me, req, Origin::Api).await.unwrap_err();
        assert!(e.message.contains("compliance_blocked"), "{}", e.message);
        let types = event_types(&pool, &id).await;
        assert_eq!(types.last().map(String::as_str), Some("order_rejected"), "{types:?}");
        let reason: String = sqlx::query_scalar("SELECT payload_json->'payload'->>'reason' FROM order_event WHERE order_id = $1::uuid AND event_type = 'order_rejected'")
            .bind(&id).fetch_one(&pool).await.unwrap();
        assert!(reason.starts_with("compliance:rule:no_instrument_class:SPOT"), "{reason}");
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_pass_with_rules_writes_compliance_checked() {
        let (state, me, pf, inst, _) = synthetic_world("CG5").await;
        let pool = state.pool().clone();
        // No settings: no event. Stops stay armed, so no venue id is needed.
        let plain = stop_request(pf, inst, serde_json::json!({}));
        let plain_id = plain.order_id.clone();
        submit(&state, &me, plain, Origin::Api).await.unwrap();
        assert!(!event_types(&pool, &plain_id).await.contains(&"compliance_checked".to_string()));
        // A rule that applies: one event, right after the submit.
        sqlx::query("INSERT INTO portfolio_rule (portfolio_id, kind, value) VALUES ($1, 'NO_ASSET_CLASS', 'FX')").bind(pf).execute(&pool).await.unwrap();
        let ruled = stop_request(pf, inst, serde_json::json!({}));
        let ruled_id = ruled.order_id.clone();
        submit(&state, &me, ruled, Origin::Api).await.unwrap();
        let types = event_types(&pool, &ruled_id).await;
        assert_eq!(&types[..2], ["order_submitted", "compliance_checked"], "{types:?}");
        let version: i64 = sqlx::query_scalar("SELECT version FROM order_state WHERE order_id = $1::uuid").bind(&ruled_id).fetch_one(&pool).await.unwrap();
        assert_eq!(version, types.len() as i64);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn compliance_runs_after_risk() {
        let (state, me, pf, inst, _) = synthetic_world("CG6").await;
        let pool = state.pool().clone();
        restrict(&pool, inst).await;
        sqlx::query("INSERT INTO portfolio_rule (portfolio_id, kind, value) VALUES ($1, 'NO_ASSET_CLASS', 'CRYPTO')").bind(pf).execute(&pool).await.unwrap();
        crate::risk_kill::tighten(&state, pf, crate::domain::orders::risk::TradingState::Halted, "pm").await.unwrap();
        let e = submit(&state, &me, buy_limit(pf, inst), Origin::Api).await.unwrap_err();
        assert!(e.message.contains("trading_halted") && !e.message.contains("compliance"), "{}", e.message);
    }

    // ── Approval hold ────────────────────────────────────────────────────────

    /// An approval threshold. The portfolio gets the test instruments' currency as its base, so orders can be valued.
    pub(crate) async fn set_threshold(pool: &sqlx::PgPool, pf: Uuid, threshold: f64) {
        sqlx::query("UPDATE portfolio SET base_currency = (SELECT code FROM currency ORDER BY code LIMIT 1) WHERE id = $1").bind(pf).execute(pool).await.unwrap();
        sqlx::query("INSERT INTO portfolio_approval (portfolio_id, threshold_notional) VALUES ($1, $2)")
            .bind(pf).bind(threshold).execute(pool).await.unwrap();
    }

    /// The order a buy limit of 1 at 100 makes: notional 100 in the base currency.
    pub(crate) async fn held_order(state: &AppState, me: &AuthContext, pf: Uuid, inst: i64) -> String {
        set_threshold(state.pool(), pf, 50.0).await;
        let req = buy_limit(pf, inst);
        let id = req.order_id.clone();
        submit(state, me, req, Origin::Api).await.unwrap();
        id
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn an_order_over_the_threshold_is_held_and_not_routed() {
        let (state, me, pf, inst, venue) = synthetic_world("AP1").await;
        let pool = state.pool().clone();
        let id = held_order(&state, &me, pf, inst).await;
        let (status, external, reason, expires): (String, Option<String>, Option<String>, Option<chrono::DateTime<Utc>>) =
            sqlx::query_as("SELECT status, external_order_id, approval_reason, approval_expires_at FROM order_state WHERE order_id = $1::uuid")
                .bind(&id).fetch_one(&pool).await.unwrap();
        assert_eq!((status.as_str(), external), ("pending_approval", None));
        assert!(reason.unwrap().contains("approval threshold"));
        let minutes = (expires.unwrap() - Utc::now()).num_minutes();
        assert!((1438..=1440).contains(&minutes), "{minutes}");
        assert_eq!(event_types(&pool, &id).await, ["order_submitted", "compliance_checked", "approval_requested"]);
        let version: i64 = sqlx::query_scalar("SELECT version FROM order_state WHERE order_id = $1::uuid").bind(&id).fetch_one(&pool).await.unwrap();
        assert_eq!(version, 3);
        assert_eq!(venue.0.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn an_order_at_the_threshold_routes() {
        let (state, me, pf, inst, _) = synthetic_world("AP2").await;
        set_threshold(state.pool(), pf, 100.0).await;
        let req = buy_limit(pf, inst);
        let id = req.order_id.clone();
        submit(&state, &me, req, Origin::Api).await.unwrap();
        let status: String = sqlx::query_scalar("SELECT status FROM order_state WHERE order_id = $1::uuid").bind(&id).fetch_one(state.pool()).await.unwrap();
        assert_ne!(status, "pending_approval");
        assert!(!event_types(state.pool(), &id).await.contains(&"approval_requested".to_string()));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_pending_order_counts_as_open_for_the_order_cap() {
        let (state, me, pf, inst, _) = synthetic_world("AP3").await;
        sqlx::query("INSERT INTO portfolio_limit (portfolio_id, max_open_orders) VALUES ($1, 1)").bind(pf).execute(state.pool()).await.unwrap();
        held_order(&state, &me, pf, inst).await;
        let e = submit(&state, &me, buy_limit(pf, inst), Origin::Api).await.unwrap_err();
        assert_eq!(e.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", e.message);
        assert!(e.message.contains("open orders") || e.message.contains("max_open"), "{}", e.message);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_pending_order_counts_as_working_exposure() {
        let (state, me, pf, inst, _) = synthetic_world("AP4").await;
        // Gross limit of 150: one held buy of 100 fits, a second does not.
        sqlx::query("INSERT INTO portfolio_limit (portfolio_id, max_gross_exposure) VALUES ($1, 150)").bind(pf).execute(state.pool()).await.unwrap();
        held_order(&state, &me, pf, inst).await;
        let e = submit(&state, &me, buy_limit(pf, inst), Origin::Api).await.unwrap_err();
        assert_eq!(e.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", e.message);
        assert!(e.message.contains("exposure"), "{}", e.message);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn the_submitter_can_cancel_a_pending_order_locally() {
        let (state, me, pf, inst, venue) = synthetic_world("AP5").await;
        let id = held_order(&state, &me, pf, inst).await;
        let outcome = cancel_one(&state, &me, Uuid::parse_str(&id).unwrap(), Some("changed my mind".into())).await.unwrap();
        assert!(matches!(outcome, CancelOutcome::Canceled));
        let status: String = sqlx::query_scalar("SELECT status FROM order_state WHERE order_id = $1::uuid").bind(&id).fetch_one(state.pool()).await.unwrap();
        assert_eq!(status, "canceled");
        assert_eq!(venue.0.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_cancel_racing_another_cancel_gets_a_version_conflict() {
        let (state, me, pf, inst, _) = synthetic_world("AP6").await;
        let id = Uuid::parse_str(&held_order(&state, &me, pf, inst).await).unwrap();
        let row = sqlx::query(&format!("SELECT {STATE_COLUMNS} FROM order_state WHERE order_id = $1")).bind(id).fetch_one(state.pool()).await.unwrap();
        let stale = state_from_row(&row).unwrap();
        let mut tx = state.pool().begin().await.unwrap();
        cancel_locally(&mut tx, stale.clone(), None, "a").await.unwrap();
        // The second canceler read the row before the first one wrote it.
        let e = cancel_locally(&mut tx, stale, None, "b").await.unwrap_err();
        assert_eq!(e.status, StatusCode::CONFLICT, "{}", e.message);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_pending_synthetic_stop_is_held() {
        let (state, me, pf, inst, venue) = synthetic_world("AP7").await;
        set_threshold(state.pool(), pf, 50.0).await;
        // Sell stop of 1 at 100, valued at the stop price.
        let req = stop_request(pf, inst, serde_json::json!({ "limit_price": null }));
        let id = req.order_id.clone();
        submit(&state, &me, req, Origin::Api).await.unwrap();
        let (status, _, external, armed_at) = stop_row(state.pool(), &id).await;
        assert_eq!((status.as_str(), external), ("pending_approval", None));
        assert!(armed_at.is_none());
        assert_eq!(event_types(state.pool(), &id).await, ["order_submitted", "compliance_checked", "approval_requested"]);
        assert_eq!(venue.0.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_strategy_order_over_the_threshold_is_blocked_not_held() {
        let (state, _, _, inst, _) = synthetic_world("AP8").await;
        let pool = state.pool().clone();
        let code = test_support::seed_strategy(&pool).await;
        let (spf, service): (Uuid, Uuid) = sqlx::query_as("SELECT portfolio_id, principal_id FROM strategy WHERE code = $1")
            .bind(&code).fetch_one(&pool).await.unwrap();
        let account = test_support::seed_account(&pool, spf).await;
        let conn: String = sqlx::query_scalar("SELECT broker_connection_code FROM account WHERE id = $1").bind(account).fetch_one(&pool).await.unwrap();
        sqlx::query("INSERT INTO broker_instrument (instrument_id, broker_code, broker_symbol, is_tradeable) VALUES ($1, $2, 'ASYM', true)")
            .bind(inst).bind(&conn).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO strategy_connection (strategy_code, broker_code, account_id) VALUES ($1, $2, $3)")
            .bind(&code).bind(&conn).bind(account).execute(&pool).await.unwrap();
        state.strategies().reload(&pool).await.unwrap();
        state.marks().set(inst, 0.9, 1.1, None, "TEST", false);
        set_threshold(&pool, spf, 0.5).await;
        let auth = AuthContext::machine(service, "svc".into());
        let req = request(spf, "ASYM", &conn);
        let id = req.order_id.clone();
        let e = submit(&state, &auth, req, Origin::Api).await.unwrap_err();
        assert!(e.message.contains("compliance_blocked"), "{}", e.message);
        let status: String = sqlx::query_scalar("SELECT status FROM order_state WHERE order_id = $1::uuid").bind(&id).fetch_one(&pool).await.unwrap();
        assert_eq!(status, "rejected");
    }

    // ── Block orders ─────────────────────────────────────────────────────────

    /// A trader who may allocate from the staging portfolio, and `n` child portfolios the trader may trade in.
    async fn block_world(suffix: &str, n: usize) -> (AppState, AuthContext, Uuid, i64, Vec<Uuid>) {
        let (state, me, pf, inst, _) = synthetic_world(suffix).await;
        let pool = state.pool().clone();
        g_defaults(&pool, &[crate::access_grants::GrantKey::Orders, crate::access_grants::GrantKey::Allocate]).await;
        sqlx::query("UPDATE principal_portfolio_grant SET can_allocate = true WHERE principal_id = $1 AND portfolio_id = $2")
            .bind(me.principal_id).bind(pf).execute(&pool).await.unwrap();
        let mut kids = Vec::new();
        for _ in 0..n {
            let kid = crate::groups_api::tests::portfolio(&pool).await;
            sqlx::query("INSERT INTO principal_portfolio_grant (id, principal_id, portfolio_id, can_view, can_trade) VALUES ($1, $2, $3, true, true)")
                .bind(Uuid::new_v4()).bind(me.principal_id).bind(kid).execute(&pool).await.unwrap();
            kids.push(kid);
        }
        (state, me, pf, inst, kids)
    }

    /// A buy limit of `qty` at 100, split in equal weights.
    fn block_request(pf: Uuid, inst: i64, kids: &[Uuid], qty: f64) -> SubmitOrderRequest {
        let legs: Vec<_> = kids.iter().map(|k| serde_json::json!({ "portfolio_id": k.to_string(), "weight": 1.0 })).collect();
        let mut req = buy_limit(pf, inst);
        req.quantity = qty;
        req.allocation = Some(serde_json::from_value(serde_json::json!({ "mode": "weight", "legs": legs })).unwrap());
        req
    }

    async fn order_rows(pool: &sqlx::PgPool, id: &str) -> (i64, i64) {
        let o = sqlx::query_scalar("SELECT count(*) FROM order_state WHERE order_id = $1::uuid").bind(id).fetch_one(pool).await.unwrap();
        let p = sqlx::query_scalar("SELECT count(*) FROM allocation_plan WHERE order_id = $1::uuid").bind(id).fetch_one(pool).await.unwrap();
        (o, p)
    }

    async fn kid_code(pool: &sqlx::PgPool, kid: Uuid) -> String {
        sqlx::query_scalar("SELECT code FROM portfolio WHERE id = $1").bind(kid).fetch_one(pool).await.unwrap()
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_good_block_stores_its_plan_with_the_order() {
        let (state, me, pf, inst, kids) = block_world("BK1", 2).await;
        let pool = state.pool().clone();
        let req = block_request(pf, inst, &kids, 10.0);
        let id = req.order_id.clone();
        submit(&state, &me, req, Origin::Api).await.unwrap();
        let status: String = sqlx::query_scalar("SELECT status FROM order_state WHERE order_id = $1::uuid").bind(&id).fetch_one(&pool).await.unwrap();
        // The test venue takes the order at once.
        assert!(["submitted", "routed"].contains(&status.as_str()), "{status}");
        let plan: (String, String) = sqlx::query_as("SELECT mode, status FROM allocation_plan WHERE order_id = $1::uuid").bind(&id).fetch_one(&pool).await.unwrap();
        assert_eq!(plan, ("weight".to_string(), "pending".to_string()));
        let legs: Vec<Uuid> = sqlx::query_scalar("SELECT portfolio_id FROM allocation_plan_leg WHERE order_id = $1::uuid ORDER BY position").bind(&id).fetch_all(&pool).await.unwrap();
        assert_eq!(legs, kids);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn block_refused_when_a_child_is_restricted() {
        let (state, me, pf, inst, kids) = block_world("BK2", 2).await;
        let pool = state.pool().clone();
        sqlx::query("INSERT INTO portfolio_rule (portfolio_id, kind, value) VALUES ($1, 'NO_INSTRUMENT_CLASS', 'SPOT')").bind(kids[1]).execute(&pool).await.unwrap();
        let req = block_request(pf, inst, &kids, 10.0);
        let id = req.order_id.clone();
        let e = submit(&state, &me, req, Origin::Api).await.unwrap_err();
        assert!(e.message.contains("compliance_blocked") || e.message.contains("compliance:"), "{}", e.message);
        assert!(e.message.contains(&kid_code(&pool, kids[1]).await), "{}", e.message);
        assert_eq!(order_rows(&pool, &id).await, (1, 0));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn block_refused_when_a_child_would_be_held() {
        let (state, me, pf, inst, kids) = block_world("BK3", 2).await;
        let pool = state.pool().clone();
        set_threshold(&pool, kids[0], 100.0).await;
        let req = block_request(pf, inst, &kids, 10.0);
        let id = req.order_id.clone();
        let e = submit(&state, &me, req, Origin::Api).await.unwrap_err();
        assert!(e.message.contains("needs approval") && e.message.contains(&kid_code(&pool, kids[0]).await), "{}", e.message);
        assert_eq!(order_rows(&pool, &id).await, (1, 0));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn block_refused_when_the_staging_portfolio_would_hold_it() {
        let (state, me, pf, inst, kids) = block_world("BK3S", 2).await;
        let pool = state.pool().clone();
        set_threshold(&pool, pf, 100.0).await;
        let req = block_request(pf, inst, &kids, 10.0);
        let id = req.order_id.clone();
        let e = submit(&state, &me, req, Origin::Api).await.unwrap_err();
        assert!(e.message.contains("block_needs_approval"), "{}", e.message);
        assert_eq!(order_rows(&pool, &id).await, (1, 0));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn block_refused_when_a_child_is_halted() {
        let (state, me, pf, inst, kids) = block_world("BK4", 2).await;
        let pool = state.pool().clone();
        sqlx::query("UPDATE portfolio SET trading_state = 'HALTED' WHERE id = $1").bind(kids[1]).execute(&pool).await.unwrap();
        let e = submit(&state, &me, block_request(pf, inst, &kids, 10.0), Origin::Api).await.unwrap_err();
        assert!(e.message.contains("trading_halted") && e.message.contains(&kid_code(&pool, kids[1]).await), "{}", e.message);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn block_refused_when_a_child_breaches_a_limit() {
        let (state, me, pf, inst, kids) = block_world("BK5", 2).await;
        let pool = state.pool().clone();
        sqlx::query("INSERT INTO risk_limits (portfolio_id, instrument_id, max_order_quantity) VALUES ($1, $2, 2)")
            .bind(kids[0]).bind(inst.to_string()).execute(&pool).await.unwrap();
        // The block (10) is under no limit on staging. The child share (5) is over its limit (2).
        let req = block_request(pf, inst, &kids, 10.0);
        let id = req.order_id.clone();
        let e = submit(&state, &me, req, Origin::Api).await.unwrap_err();
        assert!(e.message.contains("risk check failed") && e.message.contains(&kid_code(&pool, kids[0]).await), "{}", e.message);
        assert_eq!(order_rows(&pool, &id).await, (1, 0));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn block_needs_orders_create_on_every_child() {
        let (state, me, pf, inst, mut kids) = block_world("BK6", 1).await;
        let pool = state.pool().clone();
        kids.push(crate::groups_api::tests::portfolio(&pool).await);
        let req = block_request(pf, inst, &kids, 10.0);
        let id = req.order_id.clone();
        let e = submit(&state, &me, req, Origin::Api).await.unwrap_err();
        assert_eq!(e.status, StatusCode::FORBIDDEN);
        assert_eq!(order_rows(&pool, &id).await, (0, 0));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn block_needs_can_allocate_on_the_staging_portfolio() {
        let (state, me, pf, inst, kids) = block_world("BK7", 2).await;
        let pool = state.pool().clone();
        sqlx::query("UPDATE principal_portfolio_grant SET can_allocate = false WHERE principal_id = $1").bind(me.principal_id).execute(&pool).await.unwrap();
        let req = block_request(pf, inst, &kids, 10.0);
        let id = req.order_id.clone();
        let e = submit(&state, &me, req, Origin::Api).await.unwrap_err();
        assert_eq!(e.status, StatusCode::FORBIDDEN);
        assert_eq!(order_rows(&pool, &id).await, (0, 0));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn block_refused_for_stop_and_contingent_orders() {
        let (state, me, pf, inst, kids) = block_world("BK8", 2).await;
        let pool = state.pool().clone();
        let mut stop = block_request(pf, inst, &kids, 10.0);
        stop.order_type = OrderType::Stop;
        stop.stop_price = Some(100.0);
        let e = submit(&state, &me, stop, Origin::Api).await.unwrap_err();
        assert_eq!(e.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", e.message);
        let mut bracket = block_request(pf, inst, &kids, 10.0);
        bracket.contingency = Some(crate::handlers::ContingencyRequest::Bracket { take_profit: 110.0, stop_loss: 90.0, stop_limit: None });
        let id = bracket.order_id.clone();
        let e = submit(&state, &me, bracket, Origin::Api).await.unwrap_err();
        assert_eq!(e.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", e.message);
        assert_eq!(order_rows(&pool, &id).await, (0, 0));
        // The second order of an OCO pair may not be a block either.
        let mut oco = buy_limit(pf, inst);
        oco.contingency = Some(crate::handlers::ContingencyRequest::Oco { other: Box::new(block_request(pf, inst, &kids, 10.0)) });
        let e = submit(&state, &me, oco, Origin::Api).await.unwrap_err();
        assert_eq!(e.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", e.message);
        let plans: i64 = sqlx::query_scalar("SELECT count(*) FROM allocation_plan WHERE order_id IN (SELECT order_id FROM order_state WHERE portfolio_id = $1)")
            .bind(pf).fetch_one(&pool).await.unwrap();
        assert_eq!(plans, 0);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn block_refused_from_fix_and_strategy_origins() {
        let (state, me, pf, inst, kids) = block_world("BK9", 2).await;
        let pool = state.pool().clone();
        for origin in [Origin::Fix { cl_ord_id: "c1".into() }, Origin::Flatten, Origin::External] {
            let req = block_request(pf, inst, &kids, 10.0);
            let id = req.order_id.clone();
            let e = submit(&state, &me, req, origin).await.unwrap_err();
            assert_eq!(e.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", e.message);
            assert_eq!(order_rows(&pool, &id).await, (0, 0));
        }
        // A strategy portfolio may not hold a block.
        let code = test_support::seed_strategy(&pool).await;
        let (spf, service): (Uuid, Uuid) = sqlx::query_as("SELECT portfolio_id, principal_id FROM strategy WHERE code = $1")
            .bind(&code).fetch_one(&pool).await.unwrap();
        state.strategies().reload(&pool).await.unwrap();
        let auth = AuthContext::machine(service, "svc".into());
        let e = submit(&state, &auth, block_request(spf, inst, &kids, 10.0), Origin::Api).await.unwrap_err();
        assert_eq!(e.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", e.message);
        // And a strategy portfolio may not be a child.
        let e = submit(&state, &me, block_request(pf, inst, &[kids[0], spf], 10.0), Origin::Api).await.unwrap_err();
        assert!(e.status == StatusCode::FORBIDDEN || e.status == StatusCode::UNPROCESSABLE_ENTITY, "{}", e.message);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_bad_plan_is_refused_before_anything_is_written() {
        let (state, me, pf, inst, kids) = block_world("BK10", 2).await;
        let pool = state.pool().clone();
        let mut req = block_request(pf, inst, &kids, 10.0);
        req.allocation.as_mut().unwrap().mode = "fixed".into();
        let id = req.order_id.clone();
        let e = submit(&state, &me, req, Origin::Api).await.unwrap_err();
        assert_eq!(e.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", e.message);
        assert_eq!(order_rows(&pool, &id).await, (0, 0));
        // The staging portfolio is not a leg.
        let e = submit(&state, &me, block_request(pf, inst, &[pf, kids[0]], 10.0), Origin::Api).await.unwrap_err();
        assert_eq!(e.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", e.message);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_refused_block_stores_no_plan() {
        let (state, me, pf, inst, kids) = block_world("BK11", 2).await;
        let pool = state.pool().clone();
        sqlx::query("UPDATE portfolio SET trading_state = 'HALTED' WHERE id = $1").bind(kids[0]).execute(&pool).await.unwrap();
        let req = block_request(pf, inst, &kids, 10.0);
        let id = req.order_id.clone();
        submit(&state, &me, req, Origin::Api).await.unwrap_err();
        let (orders, plans) = order_rows(&pool, &id).await;
        assert_eq!(plans, 0);
        let status: String = sqlx::query_scalar("SELECT status FROM order_state WHERE order_id = $1::uuid").bind(&id).fetch_one(&pool).await.unwrap();
        assert_eq!((orders, status.as_str()), (1, "rejected"));
        let legs: i64 = sqlx::query_scalar("SELECT count(*) FROM allocation_plan_leg WHERE order_id = $1::uuid").bind(&id).fetch_one(&pool).await.unwrap();
        assert_eq!(legs, 0);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_close_in_a_long_only_child_passes() {
        let (state, me, pf, inst, kids) = block_world("BK12", 2).await;
        let pool = state.pool().clone();
        for kid in &kids {
            sqlx::query("INSERT INTO portfolio_rule (portfolio_id, kind) VALUES ($1, 'LONG_ONLY')").bind(kid).execute(&pool).await.unwrap();
            set_position(&pool, *kid, inst, 5.0).await;
        }
        let mut sell = block_request(pf, inst, &kids, 8.0);
        sell.side = crate::domain::orders::state::OrderSide::Sell;
        let sell_id = sell.order_id.clone();
        submit(&state, &me, sell, Origin::Api).await.unwrap();
        // The audit lists each child's rules, tagged with its code.
        let audit: String = sqlx::query_scalar("SELECT payload_json::text FROM order_event WHERE order_id = $1::uuid AND event_type = 'compliance_checked'")
            .bind(&sell_id).fetch_one(&pool).await.unwrap();
        assert!(audit.contains(&kid_code(&pool, kids[1]).await), "{audit}");
        // A share above the position would go short: refused.
        let mut big = block_request(pf, inst, &kids, 12.0);
        big.side = crate::domain::orders::state::OrderSide::Sell;
        let e = submit(&state, &me, big, Origin::Api).await.unwrap_err();
        assert!(e.message.contains("compliance"), "{}", e.message);
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn crossed_blocks_do_not_deadlock() {
        let (state, me, a, inst, kids) = block_world("BK13", 1).await;
        let pool = state.pool().clone();
        let b = kids[0];
        let first = block_request(a, inst, &[b], 10.0);
        let first_id = first.order_id.clone();
        submit(&state, &me, first, Origin::Api).await.unwrap();
        let conn: String = sqlx::query_scalar("SELECT broker_connection_code FROM order_state WHERE order_id = $1::uuid").bind(&first_id).fetch_one(&pool).await.unwrap();
        grant_venues(&pool, b, &[&conn]).await;
        sqlx::query("UPDATE principal_portfolio_grant SET can_allocate = true WHERE principal_id = $1 AND portfolio_id = $2")
            .bind(me.principal_id).bind(b).execute(&pool).await.unwrap();
        for _ in 0..10 {
            let (x, y) = tokio::join!(
                submit(&state, &me, block_request(a, inst, &[b], 10.0), Origin::Api),
                submit(&state, &me, block_request(b, inst, &[a], 10.0), Origin::Api),
            );
            // The test venue may reuse an external id; only a deadlock fails this test.
            assert!(!format!("{x:?}{y:?}").contains("deadlock"), "{x:?} {y:?}");
        }
    }

    fn flagged(reduce_only: bool, post_only: bool) -> SubmitOrder {
        let mut cmd = g_request(Uuid::new_v4(), 1).into_command(Uuid::new_v4().to_string(), 1);
        cmd.reduce_only = reduce_only;
        cmd.post_only = post_only;
        cmd
    }

    #[test]
    fn flags_go_only_to_a_venue_that_takes_them() {
        assert!(venue_takes_flags("BINANCE", &flagged(false, false)).is_ok());
        let err = venue_takes_flags("BINANCE", &flagged(true, false)).unwrap_err();
        assert_eq!(err.message, "BINANCE does not take reduce-only orders");
        let err = venue_takes_flags("ALPACA", &flagged(false, true)).unwrap_err();
        assert_eq!(err.message, "ALPACA does not take post-only orders");
        assert!(venue_takes_flags("HYPERLIQUID", &flagged(true, true)).is_ok());
    }

    fn capacity(max_buy: f64, max_sell: f64) -> gateway::margin::OrderCapacity {
        gateway::margin::OrderCapacity {
            symbol: "BTC".into(),
            leverage: gateway::margin::Leverage { value: 10.0, mode: gateway::margin::MarginMode::Cross },
            max_buy,
            max_sell,
            mark_price: Some(100.0),
        }
    }

    #[test]
    fn an_order_above_the_free_margin_on_its_side_is_refused() {
        let buy = flagged(false, false);
        assert!(over_capacity(&capacity(1.0, 0.0), &buy).is_none());
        let refused = over_capacity(&capacity(0.5, 9.0), &buy).unwrap();
        assert_eq!(refused.code, "insufficient_margin");
        assert_eq!(refused.message, "not enough free margin: the account can buy at most 0.5 BTC at 10x cross");
        let sell = SubmitOrder { side: crate::domain::orders::state::OrderSide::Sell, ..buy };
        assert!(over_capacity(&capacity(0.5, 9.0), &sell).is_none());
    }

    /// A margin venue: it records each order's flags and allows buying 2 and selling 5.
    #[derive(Default)]
    struct MarginVenue(std::sync::Mutex<Vec<(String, bool, bool)>>);

    #[async_trait::async_trait]
    impl gateway::adapter::BrokerAdapter for MarginVenue {
        async fn submit_order(&self, req: &BrokerOrderRequest) -> Result<gateway::adapter::BrokerOrderResponse, BrokerError> {
            self.0.lock().unwrap().push((req.side.clone(), req.reduce_only, req.post_only));
            Ok(gateway::adapter::BrokerOrderResponse { external_order_id: Uuid::new_v4().to_string() })
        }
        async fn cancel_order(&self, _: &str, _: &str) -> Result<(), BrokerError> {
            Ok(())
        }
        async fn order_capacity(&self, _: &str, symbol: &str) -> Result<Option<gateway::margin::OrderCapacity>, BrokerError> {
            Ok(Some(gateway::margin::OrderCapacity { symbol: symbol.into(), ..capacity(2.0, 5.0) }))
        }
    }

    async fn margin_world(suffix: &str) -> (AppState, AuthContext, Uuid, i64, Arc<MarginVenue>) {
        let pool = crate::authz_schema_tests::migrated_db().await;
        let state = test_support::state(pool.clone());
        let pf = crate::groups_api::tests::portfolio(&pool).await;
        let me = g_trader(&pool, pf).await;
        let inst = g_instrument(&pool, suffix).await;
        sqlx::query("UPDATE instrument SET instrument_class = 'PERPETUAL' WHERE id = $1").bind(inst).execute(&pool).await.unwrap();
        let conn = g_connection(&pool, "HYPERLIQUID").await;
        g_list(&pool, inst, "HYPERLIQUID").await;
        grant_venues(&pool, pf, &[&conn]).await;
        g_defaults(&pool, &[crate::access_grants::GrantKey::Orders]).await;
        let venue = Arc::new(MarginVenue::default());
        let mut registry = gateway::adapter::BrokerRegistry::new();
        registry.register("HYPERLIQUID", "PAPER", venue.clone());
        state.swap_registry(registry);
        (state, me, pf, inst, venue)
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_buy_above_the_free_margin_is_refused_and_kept_on_record() {
        let (state, me, pf, inst, venue) = margin_world("MRG1").await;
        let req = SubmitOrderRequest { quantity: 3.0, ..g_request(pf, inst) };
        let id = req.order_id.clone();
        let err = submit(&state, &me, req, Origin::Api).await.unwrap_err();
        assert!(err.message.contains("not enough free margin: the account can buy at most 2 GT"), "{}", err.message);
        assert!(venue.0.lock().unwrap().is_empty());
        let status: String = sqlx::query_scalar("SELECT status FROM order_state WHERE order_id = $1::uuid")
            .bind(&id)
            .fetch_one(state.pool())
            .await
            .unwrap();
        assert_eq!(status, "rejected");
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn reduce_only_skips_the_margin_check_and_both_flags_reach_the_venue() {
        let (state, me, pf, inst, venue) = margin_world("MRG2").await;
        // Larger than the buy side allows, but it only reduces.
        let reduce = SubmitOrderRequest { quantity: 3.0, reduce_only: true, ..g_request(pf, inst) };
        let reduce_id = reduce.order_id.clone();
        submit(&state, &me, reduce, Origin::Api).await.unwrap();
        let maker = SubmitOrderRequest { post_only: true, ..g_request(pf, inst) };
        submit(&state, &me, maker, Origin::Api).await.unwrap();
        assert_eq!(*venue.0.lock().unwrap(), [("buy".to_string(), true, false), ("buy".to_string(), false, true)]);
        let row = sqlx::query(&format!("SELECT {STATE_COLUMNS} FROM order_state WHERE order_id = $1::uuid"))
            .bind(&reduce_id)
            .fetch_one(state.pool())
            .await
            .unwrap();
        let stored = state_from_row(&row).unwrap();
        assert_eq!((stored.reduce_only, stored.post_only), (true, false));
    }

    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_flag_the_venue_does_not_take_is_refused_before_anything_is_written() {
        let (state, me, pf, inst, venue) = synthetic_world("FLG1").await;
        let req = SubmitOrderRequest { reduce_only: true, ..g_request(pf, inst) };
        let id = req.order_id.clone();
        let err = submit(&state, &me, req, Origin::Api).await.unwrap_err();
        assert_eq!(err.message, "BYBIT does not take reduce-only orders");
        assert_eq!(venue.0.load(std::sync::atomic::Ordering::SeqCst), 0);
        let stored: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM order_state WHERE order_id = $1::uuid)")
            .bind(&id)
            .fetch_one(state.pool())
            .await
            .unwrap();
        assert!(!stored);
    }
}
