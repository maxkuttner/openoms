use uuid::Uuid;
use chrono::{DateTime, Utc};
use sqlx::{query_scalar, PgPool, Postgres, QueryBuilder, Row};
use axum::{
    extract::Extension,
    extract::Path,
    extract::Query,
    extract::State,
    http::StatusCode,
    body::Body,
    response::{Response, IntoResponse},
    Json,
    http::Uri,
};

use serde::{Deserialize, Serialize};
use crate::algos::view::AlgoView;
use crate::fees::FeeAmount;
use crate::app_state::AppState;
use crate::domain::orders::commands;
use crate::domain::orders::commands::SubmitOrder;
use crate::domain::orders::errors::{CommandRejection, RejectionCode};
use crate::domain::orders::events::OrderDomainEvent;
use crate::auth::AuthContext;
use crate::authz::{self, Permission};
use crate::positions::{mark_position, totals, InstrumentClass, PortfolioTotals, Position};
use crate::domain::orders::state::{OrderAggregateState, OrderSide, OrderStatus, OrderType, TimeInForce};
use crate::event_store::NewOrderEvent;

/// Who to record as having caused an event.
///
/// `"oms"` is reserved for events the system generates on its own — expiry
/// sweeps, reconciliation. A command that arrived with a credential is
/// attributed to that credential's principal, whether it came from a browser
/// session or an API key.
pub(crate) fn actor_for(auth: &AuthContext) -> String {
    auth.principal_code.clone()
}

// Generic api error struct
#[derive(Debug)]
pub struct ApiError {
    
    pub status: StatusCode,
    pub message: String,

}

/// The only error bodies sent as `application/json`: fixed, server-defined
/// constants. Every other message is plain text, whatever it starts with —
/// messages can echo user input (a symbol, an id), which must never pick the
/// response's content type.
const JSON_ERROR_BODIES: &[&str] = &[crate::authz::MFA_REQUIRED_BODY];

impl ApiError {
    /// 403 `{"error":"mfa_required"}` (JSON): the action needs a session that passed MFA.
    pub fn mfa_required() -> Self {
        ApiError { status: StatusCode::FORBIDDEN, message: crate::authz::MFA_REQUIRED_BODY.to_string() }
    }
}

// Trait: to provide an error message
impl IntoResponse for ApiError {

    fn into_response(self) -> Response{
        if JSON_ERROR_BODIES.contains(&self.message.as_str()) {
            return (self.status, [(axum::http::header::CONTENT_TYPE, "application/json")], self.message).into_response();
        }
        return (self.status, self.message).into_response();
    }
}


/*
* -----------------------------
* Missing Handlers:
* TODO: 
* - orders_replace
* - orders_suspend
* - orders_release
* - orders_expire
* - orders_execution_report 
* -----------------------------
*/


// Handler: page not found
pub async fn handler_404(uri: Uri) -> impl IntoResponse {
    (
        StatusCode::NOT_FOUND,
        format!("No route found for path: {}", uri),
    )
}

/// The header `/health` carries the running OMS version in, so the cockpit can
/// show it and notice when the server was upgraded under an open tab.
pub const VERSION_HEADER: &str = "x-oms-version";

#[utoipa::path(
    get, path = "/health",
    responses((status = 200, description = "OK", body = String,
        headers(("x-oms-version" = String, description = "The running OMS version, e.g. 0.26.0"))))
)]
pub async fn health() -> impl IntoResponse {
    ([(VERSION_HEADER, env!("CARGO_PKG_VERSION"))], "OK")
}



/// Wire payload for POST /orders/submit. `account_id` is optional — when omitted it is
/// resolved to the portfolio's single granted venue listing the instrument; when present it
/// must be one of the portfolio's granted venue accounts.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct SubmitOrderRequest {
    /// Client-generated UUID; also the idempotency key (a repeat is a 409).
    #[schema(example = "3f6b1c2e-8a4d-4e5f-9b21-1c2d3e4f5a6b")]
    pub order_id: String,
    /// Your own reference string, echoed back on updates.
    #[schema(example = "my-ref-001")]
    pub client_order_id: String,
    /// Portfolio UUID the order books against.
    #[schema(example = "b2c3d4e5-6f70-4812-93a4-556677889900")]
    pub portfolio_id: String,
    /// Optional account UUID; omit to use the portfolio's single granted venue.
    #[schema(example = json!(null))]
    pub account_id: Option<String>,
    /// Instrument surrogate key (BIGINT as string), not a UUID. Omit when naming the
    /// instrument by `symbol` instead.
    #[schema(example = json!(null))]
    pub instrument_id: Option<String>,
    /// The instrument's venue-native symbol, as an alternative to `instrument_id`.
    /// Accepts the `Symbol@Venue` shorthand (`SPY260918C00770000@OPRA`) or a bare
    /// symbol qualified by the `venue` field.
    #[schema(example = "SPY260918C00770000@OPRA")]
    pub symbol: Option<String>,
    /// Venue (MIC) qualifying `symbol`. Omit when `symbol` already carries `@VENUE`,
    /// or when the symbol is unique across venues.
    #[schema(example = json!(null))]
    pub venue: Option<String>,
    pub side: OrderSide,
    pub order_type: OrderType,
    pub time_in_force: TimeInForce,
    /// Required for `limit` and `stop_limit` orders; omit for `market` and `stop`.
    #[schema(example = json!(null))]
    pub limit_price: Option<f64>,
    /// Trigger price. Required for `stop` and `stop_limit` orders; omit otherwise.
    #[schema(example = json!(null))]
    pub stop_price: Option<f64>,
    /// Trailing stop distance in price units. A `trailing_stop` takes this or `trail_percent`.
    #[serde(default)]
    #[schema(example = json!(null))]
    pub trail_amount: Option<f64>,
    /// Trailing stop distance in percent (above 0, below 100).
    #[serde(default)]
    #[schema(example = json!(null))]
    pub trail_percent: Option<f64>,
    #[schema(example = 1.0)]
    pub quantity: f64,
    /// The order may only shrink the position at the venue. Only venues that list
    /// `reduce_only` in `order_flags` take it.
    #[serde(default)]
    pub reduce_only: bool,
    /// The order must rest on the book: the venue cancels it rather than let it fill at once.
    /// Limit orders, `gtc` or `day`, on venues that list `post_only` in `order_flags`.
    #[serde(default)]
    pub post_only: bool,
    /// Links this order to others. `bracket`: this order is the entry, and two exit legs wait for it.
    /// `oco`: this order and `other` cancel each other when one fills.
    #[serde(default)]
    pub contingency: Option<ContingencyRequest>,
    /// Makes this order a block: its fills are split across the legs when it is done.
    /// Market and limit orders only. The order's portfolio is the staging book.
    #[serde(default)]
    pub allocation: Option<AllocationRequest>,
    /// Makes this order an algo parent: the OMS sends small child orders over a time window.
    /// Market and limit orders only, from the API or the web. See `AlgoRequest`.
    #[serde(default)]
    pub algo: Option<AlgoRequest>,
}

/// An execution algorithm for a parent order. The OMS cuts the order into child orders over the window
/// and shows progress, average price and slippage on the parent.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct AlgoRequest {
    /// `twap` (equal slices), `vwap` (slices that follow the volume curve) or `pov` (a share of market volume).
    #[schema(example = "twap")]
    pub kind: String,
    /// Start of the window. Omit to start now.
    #[serde(default)]
    pub start_at: Option<DateTime<Utc>>,
    /// End of the window: at most 24 hours after the start.
    pub end_at: DateTime<Utc>,
    /// Share of market volume, above 0 and at most 0.5. Required for `pov`, refused for the others.
    #[serde(default)]
    #[schema(example = json!(null))]
    pub participation: Option<f64>,
    /// Seconds between slices. Default 60, minimum 10.
    #[serde(default)]
    #[schema(example = json!(null))]
    pub slice_secs: Option<i64>,
    /// At the end of the window, send the rest as one market child. Default: leave it unfilled.
    #[serde(default)]
    pub complete_at_end: Option<bool>,
}

/// How a block order is split. `fixed`: weights are quantities that add up to the order quantity.
/// `percent`: weights add up to 100. `weight`: any positive numbers.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct AllocationRequest {
    #[schema(example = "percent")]
    pub mode: String,
    pub legs: Vec<AllocationLegRequest>,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct AllocationLegRequest {
    pub portfolio_id: Uuid,
    pub weight: f64,
    /// This leg takes the rounding rest. Default: the first leg.
    #[serde(default)]
    pub residual: Option<bool>,
}

/// A bracket or an OCO pair, linked by the OMS.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ContingencyRequest {
    /// The exit legs have the opposite side and wait until the entry is filled.
    /// The take-profit is a limit order. The stop-loss is a stop, or a stop-limit with `stop_limit` as its limit.
    Bracket { take_profit: f64, stop_loss: f64, stop_limit: Option<f64> },
    /// The second order. When either order fills, the other is canceled. Cancel either and both are canceled.
    Oco {
            other: Box<SubmitOrderRequest>,
    },
}

impl SubmitOrderRequest {
    /// `instrument_id` is the already-resolved surrogate key: the request may have
    /// named the instrument by symbol, so the caller resolves first and the command
    /// only ever carries the id.
    pub(crate) fn into_command(self, account_id: String, instrument_id: i64) -> SubmitOrder {
        SubmitOrder {
            order_id: self.order_id,
            client_order_id: self.client_order_id,
            portfolio_id: self.portfolio_id,
            account_id,
            instrument_id: instrument_id.to_string(),
            side: self.side,
            order_type: self.order_type,
            time_in_force: self.time_in_force,
            limit_price: self.limit_price,
            stop_price: self.stop_price,
            trail_amount: self.trail_amount,
            trail_percent: self.trail_percent,
            quantity: self.quantity,
            parent_order_id: None,
            spread_price: false,
            reduce_only: self.reduce_only,
            post_only: self.post_only,
        }
    }
}

/// What a route wants to do with an order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OrderAccess {
    View,
    Cancel,
}

impl OrderAccess {
    /// (permission on any order in the portfolio, permission on the caller's own).
    fn permissions(self) -> (Permission, Permission) {
        match self {
            Self::View => (Permission::OrdersViewAll, Permission::OrdersViewOwn),
            Self::Cancel => (Permission::OrdersCancelAny, Permission::OrdersCancelOwn),
        }
    }
}

pub(crate) fn forbidden() -> ApiError {
    ApiError { status: StatusCode::FORBIDDEN, message: "unauthorized".to_string() }
}

/// A 500 whose detail stays in the server log, not the response.
pub(crate) fn internal(context: &str, err: impl std::fmt::Debug) -> ApiError {
    tracing::error!(?err, "{context}");
    ApiError { status: StatusCode::INTERNAL_SERVER_ERROR, message: context.to_string() }
}

/// Assert this principal may act on the given order, by way of its portfolio and role.
///
/// Orders are reachable by UUID alone, so without this any valid trading token could
/// read or cancel any order in the system. `View` passes with `orders.view_all` in
/// the order's portfolio, or `orders.view_own` when the caller placed it; `Cancel`
/// likewise with `orders.cancel_any` / `orders.cancel_own`.
///
/// A missing order is 404 and an unentitled one is 403 — deliberately distinguished.
/// Collapsing both to 404 would hide typos behind "not found"; order ids are UUIDs, so
/// confirming one exists tells an attacker who already guessed it nothing new.
pub(crate) async fn require_order_grant(
    pool: &PgPool,
    principal_id: Uuid,
    order_id: Uuid,
    access: OrderAccess,
) -> Result<(), ApiError> {
    let row: Option<(Uuid, Uuid)> =
        sqlx::query_as("SELECT portfolio_id, principal_id FROM order_state WHERE order_id = $1")
            .bind(order_id)
            .fetch_optional(pool)
            .await
            .map_err(|err| internal("failed to check grant", err))?;
    let Some((portfolio_id, owner)) = row else {
        return Err(ApiError { status: StatusCode::NOT_FOUND, message: "order not found".to_string() });
    };
    let (any, own) = access.permissions();
    let check = |perm| authz::check(pool, principal_id, perm, portfolio_id);
    let fail = |err| internal("failed to check grant", err);
    // `any` first; the caller's own order falls back to `own`. A missing
    // access grant says which one (`not granted: <key>`).
    let denied = match check(any).await.map_err(fail)? {
        Ok(()) => return Ok(()),
        Err(denied) if owner != principal_id => denied,
        Err(_) => match check(own).await.map_err(fail)? {
            Ok(()) => return Ok(()),
            Err(denied) => denied,
        },
    };
    Err(match denied {
        authz::Denied::Access => forbidden(),
        authz::Denied::Grant(key) => authz::not_granted(key),
    })
}

/// Split the `Symbol@Venue` shorthand into its parts. `None` when there is no `@`.
///
/// `Symbol@Venue` is already this codebase's name for instrument identity (see
/// `adapters::BrokerInstrument` and migration 0017); this only makes it addressable
/// on the wire. Splits on the last `@` so a symbol containing one is still reachable
/// by qualifying it — no venue code contains `@`.
fn split_symbol_at_venue(symbol: &str) -> Option<(&str, &str)> {
    let (sym, venue) = symbol.rsplit_once('@')?;
    (!sym.is_empty() && !venue.is_empty()).then_some((sym, venue))
}

/// Resolve whichever instrument reference the request carried into the surrogate key.
///
/// Three accepted forms — `instrument_id`, `symbol` + `venue`, or `symbol` as
/// `Symbol@Venue` — because `instrument` is uniquely keyed on `(symbol, venue)`, so a
/// symbol plus its venue is as precise as the id and far easier to write by hand.
///
/// Only ACTIVE rows resolve, matching `symbology_resolver`. That means an expired
/// contract fails here with `instrument not found` rather than reaching the
/// `instrument not active` check below — the same refusal, one step earlier.
pub(crate) async fn resolve_instrument_ref(
    pool: &PgPool,
    req: &SubmitOrderRequest,
) -> Result<i64, ApiError> {
    let bad_request = |message: &str| ApiError {
        status: StatusCode::BAD_REQUEST,
        message: message.to_string(),
    };

    // The id wins when given: it is unambiguous, and honouring it keeps every existing
    // caller working unchanged.
    if let Some(id) = req.instrument_id.as_deref().filter(|s| !s.is_empty()) {
        return id.parse().map_err(|_| bad_request("instrument_id must be a BIGINT"));
    }

    let Some(symbol) = req.symbol.as_deref().filter(|s| !s.is_empty()) else {
        return Err(bad_request("one of instrument_id or symbol is required"));
    };

    // A venue in both places is a contradiction, not something to silently pick from —
    // resolving one over the other would trade on a venue the caller did not name.
    let (symbol, venue) = match (split_symbol_at_venue(symbol), req.venue.as_deref()) {
        (Some(_), Some(v)) if !v.is_empty() => {
            return Err(bad_request(
                "venue given both in symbol (SYMBOL@VENUE) and in the venue field",
            ))
        }
        (Some((s, v)), _) => (s, Some(v)),
        (None, v) => (symbol, v.filter(|v| !v.is_empty())),
    };

    if let Some(venue) = venue {
        return query_scalar::<_, i64>(
            "SELECT id FROM instrument WHERE symbol = $1 AND venue = $2 AND status = 'ACTIVE'",
        )
        .bind(symbol)
        .bind(venue)
        .fetch_optional(pool)
        .await
        .map_err(|err| ApiError {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: format!("failed to resolve instrument: {:?}", err),
        })?
        .ok_or_else(|| ApiError {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            message: "instrument not found".to_string(),
        });
    }

    // Unqualified: usable only when the symbol names exactly one instrument. Options
    // always do (one venue, OPRA); equities often do not, because the same ticker is
    // listed under several exchange labels and each maps to a distinct MIC.
    let rows = sqlx::query_as::<_, (i64, String)>(
        "SELECT id, venue FROM instrument WHERE symbol = $1 AND status = 'ACTIVE' ORDER BY venue",
    )
    .bind(symbol)
    .fetch_all(pool)
    .await
    .map_err(|err| ApiError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: format!("failed to resolve instrument: {:?}", err),
    })?;

    match rows.as_slice() {
        [(id, _)] => Ok(*id),
        [] => Err(ApiError {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            message: "instrument not found".to_string(),
        }),
        // Name the candidates: the caller cannot guess which venues exist, and the fix
        // is mechanical once they can see them.
        many => Err(ApiError {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            message: format!(
                "symbol {symbol} is ambiguous across venues: [{}] — qualify it as {symbol}@VENUE",
                many.iter().map(|(_, v)| v.as_str()).collect::<Vec<_>>().join(", ")
            ),
        }),
    }
}

/// Submit an order
#[utoipa::path(
    post, path = "/orders/submit", tag = "orders",
    request_body = SubmitOrderRequest,
    responses(
        (status = 204, description = "Order accepted and routed"),
        (status = 400, description = "Validation error"),
        (status = 403, description = "No trade grant for principal/portfolio/account"),
        (status = 409, description = "Order already exists"),
        (status = 422, description = "Instrument not found, inactive, no tradeable broker mapping, or rejected by pre-trade risk"),
        (status = 502, description = "Broker rejected the order"),
        (status = 503, description = "No broker adapter configured"),
    ),
    security(("basic_auth" = []), ("bearer_token" = []))
)]
pub async fn orders_submit(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Json(req): Json<SubmitOrderRequest>
) -> Result<Response, ApiError> {
    crate::order_entry::submit(&state, &auth, req, crate::order_entry::Origin::Api).await?;
    Ok(Response::builder()
        .status(StatusCode::NO_CONTENT)
        .body(Body::empty())
        .unwrap())
}



/// The answer to a cancel of an algo parent when a child could not be cancelled.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct CancelWarnings {
    pub warnings: Vec<String>,
}

/// Cancel an order
#[utoipa::path(
    post, path = "/orders/cancel", tag = "orders",
    request_body = CancelOrder,
    responses(
        (status = 204, description = "Cancel accepted"),
        (status = 202, description = "Cancel requested at the broker. For an algo parent whose children could not all be cancelled, a body lists them", body = CancelWarnings),
        (status = 400, description = "Invalid UUID"),
        (status = 404, description = "Order not found"),
        (status = 409, description = "Order state version mismatch"),
    ),
    security(("basic_auth" = []), ("bearer_token" = []))
)]
pub async fn orders_cancel(
    State(app_state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Json(req): Json<commands::CancelOrder>
) -> Result<Response, ApiError>{
    let order_id = Uuid::parse_str(&req.order_id).map_err(|_| ApiError {
        status: StatusCode::BAD_REQUEST,
        message: "order_id must be a UUID".to_string(),
    })?;
    let done = crate::order_entry::cancel_with_warnings(&app_state, &auth, order_id, req.reason).await?;
    let status = match done.outcome {
        crate::order_entry::CancelOutcome::Requested => StatusCode::ACCEPTED,
        crate::order_entry::CancelOutcome::Canceled => StatusCode::NO_CONTENT,
    };
    // Child cancels of an algo parent that failed: the parent's cancel stands. 202 with the list.
    if !done.warnings.is_empty() {
        return Ok((StatusCode::ACCEPTED, Json(CancelWarnings { warnings: done.warnings })).into_response());
    }
    Ok(Response::builder()
        .status(status)
        .body(Body::empty())
        .unwrap())
}


/// An order's current state plus its time fields.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct OrderDetail {
    #[serde(flatten)]
    pub state: OrderAggregateState,
    #[serde(flatten)]
    pub times: OrderTimes,
    pub updated_at: DateTime<Utc>,
    /// Set on a leg of a roll (the spread order), a bracket exit (the entry), the second order of an OCO pair (the first) or a child order of an algo parent.
    pub parent_order_id: Option<Uuid>,
    /// `bracket` or `oco` on a member of such a group. Empty on a roll leg and on any other order.
    pub contingency: Option<String>,
    /// The execution algo of an algo parent order: progress, average price and slippage. Empty on any other order.
    pub algo: Option<AlgoView>,
}

/// Get an order's current state
#[utoipa::path(
    get, path = "/orders/{id}", tag = "orders",
    params(("id" = Uuid, Path, description = "Order ID")),
    responses(
        (status = 200, description = "OK", body = OrderDetail),
        (status = 400, description = "Invalid UUID"),
        (status = 404, description = "Order not found"),
    ),
    security(("basic_auth" = []), ("bearer_token" = []))
)]
pub async fn get_order(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(order_id_str): Path<String>,
) -> Result<Json<OrderDetail>, ApiError> {
    let order_id = Uuid::parse_str(&order_id_str).map_err(|_| ApiError {
        status: StatusCode::BAD_REQUEST,
        message: "id must be a UUID".to_string(),
    })?;

    require_order_grant(state.pool(), auth.principal_id, order_id, OrderAccess::View).await?;
    load_order_detail(state.pool(), order_id).await.map(Json)
}

async fn load_order_detail(pool: &PgPool, order_id: Uuid) -> Result<OrderDetail, ApiError> {
    let row = sqlx::query(&format!(
        r#"
        SELECT
            os.order_id, os.client_order_id, os.portfolio_id, os.account_id, os.instrument_id,
            os.side, os.order_type, os.time_in_force,
            os.limit_price::double precision AS limit_price,
            os.stop_price::double precision AS stop_price,
            os.synthetic, os.trail_amount::double precision AS trail_amount,
            os.trail_percent::double precision AS trail_percent,
            os.trail_ref::double precision AS trail_ref, os.armed_at, os.reduce_only, os.post_only,
            os.original_qty::double precision AS original_qty,
            os.leaves_qty::double precision AS leaves_qty,
            os.cum_qty::double precision AS cum_qty,
            os.avg_px::double precision AS avg_px,
            os.status, os.resume_to_status, os.version, os.origin, os.parent_order_id, os.contingency,
            os.created_at, os.updated_at, {TIMES_SELECT}
        FROM order_state os
        {TIMES_LATERAL}
        WHERE os.order_id = $1
        "#,
    ))
    .bind(order_id)
    .fetch_optional(pool)
    .await
    .map_err(|err| ApiError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: format!("failed to load order: {:?}", err),
    })?
    .ok_or_else(|| ApiError {
        status: StatusCode::NOT_FOUND,
        message: "order not found".to_string(),
    })?;

    let state = OrderAggregateState {
        order_id: row.get::<Uuid, _>("order_id").to_string(),
        client_order_id: row.get("client_order_id"),
        portfolio_id: row.get::<Uuid, _>("portfolio_id").to_string(),
        account_id: row.get::<Uuid, _>("account_id").to_string(),
        instrument_id: row.get("instrument_id"),
        side: parse_order_side(row.get("side"))?,
        order_type: parse_order_type(row.get("order_type"))?,
        time_in_force: parse_time_in_force(row.get("time_in_force"))?,
        limit_price: row.get("limit_price"),
        stop_price: row.get("stop_price"),
        original_qty: row.get("original_qty"),
        leaves_qty: row.get("leaves_qty"),
        cum_qty: row.get("cum_qty"),
        avg_px: row.get("avg_px"),
        status: parse_order_status(row.get("status"))?,
        resume_to_status: row
            .get::<Option<String>, _>("resume_to_status")
            .map(parse_order_status)
            .transpose()?,
        version: row.get("version"),
        observed: row.get::<String, _>("origin") == "EXTERNAL",
        synthetic: row.get("synthetic"),
        trail_amount: row.get("trail_amount"),
        trail_percent: row.get("trail_percent"),
        trail_ref: row.get("trail_ref"),
        armed_at: row.get("armed_at"),
        reduce_only: row.get("reduce_only"),
        post_only: row.get("post_only"),
    };

    let mut conn = pool.acquire().await.map_err(|e| internal("failed to load the algo", e))?;
    let algo = crate::algos::view::load(&mut conn, order_id).await.map_err(|e| internal("failed to load the algo", e))?;
    Ok(OrderDetail { state, times: OrderTimes::from_row(&row), updated_at: row.get("updated_at"), parent_order_id: row.get("parent_order_id"), contingency: row.get("contingency"), algo })
}

/// One portfolio the caller is entitled to, with the entitlement itself.
///
/// The flags are returned rather than filtered on, so a client can grey out what it
/// cannot do instead of discovering it from a 403 mid-order.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct GrantedPortfolio {
    pub portfolio_id: String,
    pub code: String,
    pub name: String,
    pub status: String,
    pub base_currency: Option<String>,
    pub can_trade: bool,
    pub can_view: bool,
    pub can_allocate: bool,
}

/// The portfolios this principal may act on.
///
/// Exists so a trading token is self-sufficient: every other trading route needs a
/// portfolio UUID, and without this the caller has to be handed one out of band (or
/// read the admin surface, which is exactly the authority a trading token must not
/// have). Scope is the principal's own grants — there is no filter to widen it.
#[utoipa::path(
    get, path = "/portfolios", tag = "orders", operation_id = "list_my_portfolios",
    responses((status = 200, description = "OK", body = [GrantedPortfolio])),
    security(("basic_auth" = []), ("bearer_token" = []))
)]
pub async fn list_portfolios(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
) -> Result<Json<Vec<GrantedPortfolio>>, ApiError> {
    // Only portfolios the role can see anything in; `can_trade` reports whether the
    // role may actually place orders there, so a viewer's ticket stays greyed out.
    let visible = |perm| authz::visible_portfolios(state.pool(), auth.principal_id, perm);
    let fail = |e| internal("failed to list portfolios", e);
    let mut in_scope = visible(Permission::PositionsView).await.map_err(fail)?;
    in_scope.extend(visible(Permission::OrdersViewAll).await.map_err(fail)?);
    in_scope.extend(visible(Permission::OrdersViewOwn).await.map_err(fail)?);
    let can_create = visible(Permission::OrdersCreate).await.map_err(fail)?;
    let rows = sqlx::query(
        "SELECT p.id, p.code, p.name, p.status, p.base_currency, \
                g.portfolio_id = ANY($3) AS can_trade, g.can_view, g.can_allocate \
         FROM portfolio_access g \
         JOIN portfolio p ON p.id = g.portfolio_id \
         WHERE g.principal_id = $1 AND g.portfolio_id = ANY($2) AND p.status = 'ACTIVE' \
         ORDER BY p.code",
    )
    .bind(auth.principal_id)
    .bind(&in_scope)
    .bind(&can_create)
    .fetch_all(state.pool())
    .await
    .map_err(fail)?;

    Ok(Json(
        rows.into_iter()
            .map(|r| GrantedPortfolio {
                portfolio_id: r.get::<Uuid, _>("id").to_string(),
                code: r.get("code"),
                name: r.get("name"),
                status: r.get("status"),
                base_currency: r.get("base_currency"),
                can_trade: r.get("can_trade"),
                can_view: r.get("can_view"),
                can_allocate: r.get("can_allocate"),
            })
            .collect(),
    ))
}

/// List a portfolio's positions
#[utoipa::path(
    get, path = "/portfolios/{id}/positions", tag = "orders",
    params(("id" = Uuid, Path, description = "Portfolio ID")),
    responses(
        (status = 200, description = "OK", body = [Position]),
        (status = 403, description = "No view grant for principal/portfolio"),
    ),
    security(("basic_auth" = []), ("bearer_token" = []))
)]
pub async fn get_portfolio_positions(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(portfolio_id): Path<Uuid>,
) -> Result<Json<Vec<Position>>, ApiError> {
    authz::require(state.pool(), auth.principal_id, Permission::PositionsView, portfolio_id).await?;
    load_positions(&state, portfolio_id).await.map(|b| Json(b.positions))
}

/// A portfolio's positions and the base currency their money is converted into.
pub(crate) struct PositionBook {
    pub base_currency: Option<String>,
    pub positions: Vec<Position>,
}

/// Every position of the portfolio, valued and with each money field also in
/// the portfolio's base currency (see [`crate::money`] and [`crate::fx`]).
pub(crate) async fn load_positions(state: &AppState, portfolio_id: Uuid) -> Result<PositionBook, ApiError> {
    let base_currency: Option<String> = sqlx::query_scalar("SELECT base_currency FROM portfolio WHERE id = $1")
        .bind(portfolio_id)
        .fetch_optional(state.pool())
        .await
        .map_err(|e| internal("failed to load the portfolio", e))?
        .flatten();

    // contract_size scales the mark into money (x100 for options, 1 for spot).
    // LEFT JOIN: a position whose master row is missing still returns, valued at 1x.
    // position.instrument_id is TEXT holding the numeric instrument.id.
    let rows = sqlx::query(
        "SELECT p.portfolio_id, p.instrument_id, \
                p.net_qty::double precision      AS net_qty, \
                p.avg_cost::double precision     AS avg_cost, \
                p.realized_pnl::double precision AS realized_pnl, \
                p.updated_at, \
                COALESCE(i.contract_size, 1)::double precision AS contract_size, \
                COALESCE(i.instrument_class, '') AS instrument_class, \
                COALESCE(i.currency, 'XXX') AS currency, \
                i.symbol AS instrument_symbol, i.name AS instrument_name, i.venue \
         FROM position p \
         LEFT JOIN instrument i ON i.id::text = p.instrument_id \
         WHERE p.portfolio_id = $1 ORDER BY p.instrument_id",
    )
    .bind(portfolio_id)
    .fetch_all(state.pool())
    .await
    .map_err(|err| ApiError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: format!("failed to load positions: {:?}", err),
    })?;

    let instruments: Vec<(i64, Option<String>)> = rows
        .iter()
        .filter_map(|r| Some((r.get::<String, _>("instrument_id").parse::<i64>().ok()?, r.get::<Option<String>, _>("venue"))))
        .collect();
    let priced = crate::pricing::price_all(state, &instruments, Utc::now())
        .await
        .map_err(pricing_error)?;
    let mut other_fees = crate::fees::other_fees_by_instrument(state.pool(), portfolio_id)
        .await
        .map_err(|err| ApiError {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: format!("failed to load position fees: {:?}", err),
        })?;

    // One converter for every amount on the page: the row currencies and the
    // currencies of the other fees.
    let mut currencies: Vec<String> = rows.iter().map(|r| r.get::<String, _>("currency")).collect();
    currencies.extend(other_fees.values().flatten().map(|f| f.currency.clone()));
    let fx = crate::fx::converter(state, base_currency.as_deref(), &currencies, Utc::now())
        .await
        .map_err(pricing_error)?;

    let unknown = crate::pricing::Priced {
        valuation: crate::valuation::Valuation::NoPrice { reason: "unknown instrument".into() },
        prev_close: None,
    };
    let positions = rows
        .iter()
        .map(|r| {
            let instrument_id: String = r.get("instrument_id");
            let net_qty: f64 = r.get("net_qty");
            let avg_cost: f64 = r.get("avg_cost");
            let contract_size: f64 = r.get("contract_size");
            let class = InstrumentClass::from_db(&r.get::<String, _>("instrument_class"));
            let p = instrument_id.parse::<i64>().ok().and_then(|id| priced.get(&id)).unwrap_or(&unknown);
            let currency: String = r.get("currency");
            let marked = mark_position(class, net_qty, avg_cost, contract_size, p);
            let (realized_pnl, market_value, unrealized_pnl, day_pnl) =
                Position::money_fields(&fx, &currency, r.get("realized_pnl"), &marked);

            Position {
                portfolio_id: r.get("portfolio_id"),
                other_fees: other_fees
                    .remove(&instrument_id)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|f| fx.money(f.amount, &f.currency))
                    .collect(),
                instrument_id,
                instrument_symbol: r.get("instrument_symbol"),
                instrument_name: r.get("instrument_name"),
                currency,
                net_qty,
                avg_cost,
                realized_pnl,
                market_value,
                unrealized_pnl,
                day_pnl,
                updated_at: r.get("updated_at"),
                marked,
            }
        })
        .collect();
    Ok(PositionBook { base_currency, positions })
}

/// Totals of a portfolio's positions
///
/// In the base currency (`base`), from each row's converted amounts, and per
/// currency in its own amounts (`currencies`, never added across currencies).
/// Mark-dependent sums cover only positions with a value; the `*_missing`
/// counts say how many open positions were left out.
#[utoipa::path(
    get, path = "/portfolios/{id}/totals", tag = "orders",
    params(("id" = Uuid, Path, description = "Portfolio ID")),
    responses(
        (status = 200, description = "OK", body = PortfolioTotals),
        (status = 403, description = "No view grant for principal/portfolio"),
    ),
    security(("basic_auth" = []), ("bearer_token" = []))
)]
pub async fn get_portfolio_totals(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(portfolio_id): Path<Uuid>,
) -> Result<Json<PortfolioTotals>, ApiError> {
    authz::require(state.pool(), auth.principal_id, Permission::PositionsView, portfolio_id).await?;
    let book = load_positions(&state, portfolio_id).await?;
    Ok(Json(totals(&book.positions, book.base_currency.as_deref())))
}

/// One (broker_instrument, broker_connection) pair's usability for a
/// specific portfolio. Checked in this exact order — the response always
/// names the single most fundamental blocker, not every applicable one.
/// `connection_status` is `None` both when no broker_connection row exists
/// at all for this broker_code, and when sqlx reads a NULL from the LEFT
/// JOIN — both cases mean "nothing to route through", same as an inactive
/// connection.
fn classify_venue(
    is_tradeable: bool,
    connection_status: Option<&str>,
    has_account: bool,
) -> (bool, Option<&'static str>) {
    if !is_tradeable {
        return (false, Some("not tradeable on this broker"));
    }
    if connection_status != Some("ACTIVE") {
        return (false, Some("broker connection is not active"));
    }
    if !has_account {
        return (false, Some("no account on this connection for this portfolio"));
    }
    (true, None)
}

#[derive(serde::Serialize, utoipa::ToSchema)]
pub struct VenueOption {
    pub broker_code: String,
    pub environment: Option<String>,
    pub broker_connection_code: Option<String>,
    pub account_id: Option<Uuid>,
    pub eligible: bool,
    pub reason: Option<String>,
    /// The order types the venue holds itself.
    pub native_order_types: Vec<String>,
    /// The groups (`bracket`, `oco`) the venue holds itself.
    pub native_contingencies: Vec<String>,
    /// The order flags (`reduce_only`, `post_only`) the venue takes.
    pub order_flags: Vec<String>,
}

/// The contingency groups a broker holds itself, as the API names them.
fn native_contingencies(broker_code: &str) -> Vec<String> {
    gateway::connectors::by_code(broker_code)
        .map(|c| c.manifest().native_contingencies)
        .unwrap_or_default()
        .iter()
        .filter_map(|t| serde_json::to_value(t).ok()?.as_str().map(str::to_string))
        .collect()
}

/// The order flags a broker takes, as the API names them.
fn order_flags(broker_code: &str) -> Vec<String> {
    gateway::connectors::by_code(broker_code)
        .map(|c| c.manifest().order_flags)
        .unwrap_or_default()
        .iter()
        .filter_map(|t| serde_json::to_value(t).ok()?.as_str().map(str::to_string))
        .collect()
}

/// The order types a broker holds itself, as the API names them.
fn native_order_types(broker_code: &str) -> Vec<String> {
    gateway::connectors::by_code(broker_code)
        .map(|c| c.manifest().native_order_types)
        .unwrap_or_default()
        .iter()
        .filter_map(|t| serde_json::to_value(t).ok()?.as_str().map(str::to_string))
        .collect()
}

#[derive(serde::Deserialize, utoipa::IntoParams)]
pub struct VenuesQuery {
    pub instrument_id: String,
}

/// List the venues a portfolio can route an instrument to
#[utoipa::path(
    get, path = "/portfolios/{id}/venues", tag = "orders",
    params(
        ("id" = Uuid, Path, description = "Portfolio ID"),
        VenuesQuery,
    ),
    responses(
        (status = 200, description = "OK", body = [VenueOption]),
        (status = 403, description = "No view grant for principal/portfolio"),
    ),
    security(("bearer_token" = []))
)]
pub async fn get_portfolio_venues(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(portfolio_id): Path<Uuid>,
    Query(query): Query<VenuesQuery>,
) -> Result<Json<Vec<VenueOption>>, ApiError> {
    // Same scope as the portfolio's positions: any role in the portfolio at all.
    authz::require(state.pool(), auth.principal_id, Permission::PositionsView, portfolio_id).await?;

    // An unparseable instrument_id has no venues, same as a real but
    // never-synced one — excluded, not an error.
    let Ok(instrument_id) = query.instrument_id.parse::<i64>() else {
        return Ok(Json(Vec::new()));
    };

    // Only venues granted to the portfolio: their hidden account is ACTIVE
    // exactly while the grant is.
    let granted: Vec<String> = {
        let mut conn = state.pool().acquire().await.map_err(|e| internal("database error", e))?;
        crate::grants::store::active_for_portfolio(&mut conn, portfolio_id)
            .await
            .map_err(|e| internal("failed to load trading grants", e))?
            .into_iter()
            .map(|g| match g {
                crate::grants::Grant::Venue { connection, .. } => connection,
            })
            .collect()
    };
    // The same venues an order without an explicit account chooses among, so
    // the ticket shows a Venue selector exactly when submit would ask for one.
    let venues = crate::order_entry::granted_venues(state.pool(), state.contract_routes(), portfolio_id, instrument_id, &granted).await?;
    let options = crate::order_entry::offered_venues(&venues)
        .into_iter()
        .map(|v| {
            // A broker that can route a listed contract but has no row yet gets
            // one on the first order, so it counts as tradeable.
            let is_tradeable = v.mapped_tradeable.unwrap_or(true);
            let (eligible, reason) = classify_venue(is_tradeable, v.connection_status.as_deref(), true);
            VenueOption {
                native_order_types: native_order_types(&v.broker_code),
                native_contingencies: native_contingencies(&v.broker_code),
                order_flags: order_flags(&v.broker_code),
                broker_code: v.broker_code.clone(),
                environment: v.environment.clone(),
                broker_connection_code: Some(v.connection_code.clone()),
                account_id: Some(v.account_id),
                eligible,
                reason: reason.map(str::to_string),
            }
        })
        .collect();

    Ok(Json(options))
}

// ── Blotter / oversight ───────────────────────────────────────────────────────

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct BlotterFilter {
    pub status: Option<String>,
    pub portfolio_id: Option<Uuid>,
    pub instrument_id: Option<String>,
    pub principal_id: Option<Uuid>,
    pub broker_connection_code: Option<String>,
    pub side: Option<String>,
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    /// Free-text reference set at submit time — not unique, so this can
    /// match several rows sharing one strategy's generated tag.
    pub client_order_id: Option<String>,
}

/// The five time fields every order row carries, projected once for the blotter and
/// the detail endpoint. `TIMES_SELECT` and `TIMES_LATERAL` are the SQL side; both
/// expect the order table aliased `os`.
const TIMES_SELECT: &str = "COALESCE(os.venue_created_at, os.created_at) AS placed_at, \
    (os.origin = 'EXTERNAL' AND os.venue_created_at IS NULL) AS placed_is_first_seen, \
    os.last_trade_at AS trade_time, \
    COALESCE(lf.estimated, FALSE) AS trade_time_estimated";

/// Whether the latest fill's trade time is an estimate (booking time).
const TIMES_LATERAL: &str = "LEFT JOIN LATERAL ( \
    SELECT COALESCE((e.payload_json->>'trade_time_estimated')::boolean, FALSE) AS estimated \
    FROM order_event e \
    WHERE e.order_id = os.order_id \
      AND e.event_type IN ('order_filled', 'order_partially_filled') \
    ORDER BY COALESCE(e.occurred_at, e.created_at) DESC, e.global_position DESC \
    LIMIT 1) lf ON TRUE";

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct OrderTimes {
    /// When the order was placed: the venue's creation time when known, else the
    /// booking time.
    pub placed_at: DateTime<Utc>,
    /// True when `placed_at` is only when we first saw the order (an externally
    /// placed order whose venue gave no creation time).
    pub placed_is_first_seen: bool,
    /// Time of the latest booked fill; None until the order has traded.
    pub trade_time: Option<DateTime<Utc>>,
    /// When the order was booked in the OMS. Never rewritten.
    pub booked_at: DateTime<Utc>,
    /// True when the latest fill's trade time is our booking time, because the
    /// venue gave none.
    pub trade_time_estimated: bool,
}

impl OrderTimes {
    /// Reads a row built with `TIMES_SELECT` plus `os.created_at`.
    fn from_row(r: &sqlx::postgres::PgRow) -> Self {
        Self {
            placed_at: r.get("placed_at"),
            placed_is_first_seen: r.get("placed_is_first_seen"),
            trade_time: r.get("trade_time"),
            booked_at: r.get("created_at"),
            trade_time_estimated: r.get("trade_time_estimated"),
        }
    }
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct BlotterRow {
    pub order_id: Uuid,
    pub client_order_id: String,
    pub principal_id: Uuid,
    pub principal_code: String,
    pub portfolio_id: Uuid,
    pub portfolio_code: String,
    pub account_id: Uuid,
    pub broker_connection_code: String,
    pub instrument_id: String,
    pub instrument_symbol: Option<String>,
    pub instrument_name: Option<String>,
    pub side: String,
    pub order_type: String,
    pub status: String,
    pub original_qty: f64,
    pub leaves_qty: f64,
    pub cum_qty: f64,
    pub avg_px: Option<f64>,
    /// The order's limit price; None for market orders.
    pub limit_price: Option<f64>,
    /// The order's trigger price; None unless it is a stop or stop-limit order.
    pub stop_price: Option<f64>,
    /// True if the order was placed as a synthetic stop. It stays true after the trigger.
    pub synthetic: bool,
    /// Why the order was canceled or expired, from its latest such event; None when no reason was given.
    pub cancel_reason: Option<String>,
    /// Same instant as `booked_at`; kept for existing clients.
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// When the order was placed: the venue's creation time when known, else the
    /// booking time.
    pub placed_at: DateTime<Utc>,
    /// True when `placed_at` is only when we first saw the order (an externally
    /// placed order whose venue gave no creation time).
    pub placed_is_first_seen: bool,
    /// Time of the latest booked fill; None until the order has traded.
    pub trade_time: Option<DateTime<Utc>>,
    /// When the order was booked in the OMS. Never rewritten.
    pub booked_at: DateTime<Utc>,
    /// True when the latest fill's trade time is our booking time, because the
    /// venue gave none.
    pub trade_time_estimated: bool,
    /// Venue fees booked on the order, summed per currency (never FX-converted).
    pub fees: Vec<FeeAmount>,
    /// Set on a leg of a roll (the spread order), a bracket exit (the entry), the second order of an OCO pair (the first) or a child order of an algo parent.
    pub parent_order_id: Option<Uuid>,
    /// `bracket` or `oco` on a member of such a group. Empty on a roll leg and on any other order.
    pub contingency: Option<String>,
    /// The execution algo of an algo parent order: progress, average price and slippage. Empty on any other order.
    pub algo: Option<AlgoView>,
    /// True when the order is a block order: it has an allocation plan.
    pub is_block: bool,
}

/// Who a blotter query is allowed to see.
///
/// The admin blotter sees everything and may filter by principal; a trading token
/// sees only what its principal is granted. Making that a parameter of one query —
/// rather than two similar queries — is what keeps the two views from drifting into
/// disagreeing about the same order.
enum BlotterScope {
    /// Oversight: every order, `principal_id` usable as a filter.
    All,
    /// A caller's view: every order in `view_all` portfolios, and their own
    /// orders in `view_own` ones. Not a filter — a ceiling.
    Visible { principal_id: Uuid, view_all: Vec<Uuid>, view_own: Vec<Uuid> },
}

async fn load_blotter(
    state: &AppState,
    f: &BlotterFilter,
    scope: BlotterScope,
) -> Result<Vec<BlotterRow>, ApiError> {
    // Page first, then join: the scoped, filtered, ordered page is cut in a subquery,
    // so the per-order fill lookup runs for at most `limit` rows.
    let mut qb = QueryBuilder::<Postgres>::new(format!(
        "SELECT os.order_id, os.client_order_id, os.principal_id, p.code AS principal_code, \
                os.portfolio_id, pf.code AS portfolio_code, os.account_id, \
                os.broker_connection_code, os.instrument_id, \
                i.symbol AS instrument_symbol, i.name AS instrument_name, \
                os.side, os.order_type, os.status, \
                os.original_qty::double precision AS original_qty, \
                os.leaves_qty::double precision   AS leaves_qty, \
                os.cum_qty::double precision      AS cum_qty, \
                os.avg_px::double precision       AS avg_px, \
                os.limit_price::double precision  AS limit_price, \
                os.stop_price::double precision   AS stop_price, \
                os.synthetic, cr.reason AS cancel_reason, \
                os.created_at, os.updated_at, os.parent_order_id, os.contingency, \
                EXISTS (SELECT 1 FROM allocation_plan ap WHERE ap.order_id = os.order_id) AS is_block, {TIMES_SELECT} \
         FROM (SELECT * FROM order_state os WHERE TRUE",
    ));
    // Scope first, so it can never be widened by a filter appended after it.
    match scope {
        BlotterScope::All => {
            if let Some(v) = f.principal_id { qb.push(" AND os.principal_id = ").push_bind(v); }
        }
        BlotterScope::Visible { principal_id, view_all, view_own } => {
            qb.push(" AND (os.portfolio_id = ANY(")
                .push_bind(view_all)
                .push(") OR (os.portfolio_id = ANY(")
                .push_bind(view_own)
                .push(") AND os.principal_id = ")
                .push_bind(principal_id)
                .push("))");
        }
    }
    if let Some(v) = &f.status { qb.push(" AND os.status = ").push_bind(v.clone()); }
    if let Some(v) = f.portfolio_id { qb.push(" AND os.portfolio_id = ").push_bind(v); }
    if let Some(v) = &f.instrument_id { qb.push(" AND os.instrument_id = ").push_bind(v.clone()); }
    if let Some(v) = &f.client_order_id { qb.push(" AND os.client_order_id = ").push_bind(v.clone()); }
    if let Some(v) = &f.broker_connection_code {
        qb.push(" AND os.broker_connection_code = ").push_bind(v.clone());
    }
    if let Some(v) = &f.side { qb.push(" AND os.side = ").push_bind(v.clone()); }
    // since/until filter on booked time (created_at), not trade time.
    if let Some(v) = f.since { qb.push(" AND os.created_at >= ").push_bind(v); }
    if let Some(v) = f.until { qb.push(" AND os.created_at <= ").push_bind(v); }
    qb.push(" ORDER BY os.last_trade_at DESC NULLS LAST, os.created_at DESC");
    let limit = f.limit.unwrap_or(100).clamp(1, 500);
    let offset = f.offset.unwrap_or(0).max(0);
    qb.push(" LIMIT ").push_bind(limit).push(" OFFSET ").push_bind(offset);
    qb.push(format!(
        ") os {TIMES_LATERAL} \
         LEFT JOIN LATERAL ( \
             SELECT e.payload_json->'payload'->>'reason' AS reason FROM order_event e \
             WHERE e.order_id = os.order_id AND e.event_type IN ('order_canceled', 'order_expired') \
             ORDER BY e.global_position DESC LIMIT 1) cr ON os.status IN ('canceled', 'expired') \
         JOIN principal p  ON p.id  = os.principal_id \
         JOIN portfolio pf ON pf.id = os.portfolio_id \
         LEFT JOIN instrument i ON i.id::text = os.instrument_id \
         ORDER BY os.last_trade_at DESC NULLS LAST, os.created_at DESC"
    ));

    let rows = qb.build().fetch_all(state.pool()).await.map_err(|err| ApiError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: format!("failed to load blotter: {:?}", err),
    })?;

    let order_ids: Vec<Uuid> = rows.iter().map(|r| r.get("order_id")).collect();
    let mut algos = {
        let mut conn = state.pool().acquire().await.map_err(|e| internal("failed to load the algos", e))?;
        crate::algos::view::load_many(&mut conn, &order_ids).await.map_err(|e| internal("failed to load the algos", e))?
    };
    let mut fees = crate::fees::fees_by_order(state.pool(), &order_ids).await.map_err(|err| ApiError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: format!("failed to load order fees: {:?}", err),
    })?;

    let out = rows
        .iter()
        .map(|r| BlotterRow {
            fees: fees.remove(&r.get::<Uuid, _>("order_id")).unwrap_or_default(),
            parent_order_id: r.get("parent_order_id"),
            contingency: r.get("contingency"),
            is_block: r.get("is_block"),
            algo: algos.remove(&r.get::<Uuid, _>("order_id")),
            order_id: r.get("order_id"),
            client_order_id: r.get("client_order_id"),
            principal_id: r.get("principal_id"),
            principal_code: r.get("principal_code"),
            portfolio_id: r.get("portfolio_id"),
            portfolio_code: r.get("portfolio_code"),
            account_id: r.get("account_id"),
            broker_connection_code: r.get("broker_connection_code"),
            instrument_id: r.get("instrument_id"),
            instrument_symbol: r.get("instrument_symbol"),
            instrument_name: r.get("instrument_name"),
            side: r.get("side"),
            order_type: r.get("order_type"),
            status: r.get("status"),
            original_qty: r.get("original_qty"),
            leaves_qty: r.get("leaves_qty"),
            cum_qty: r.get("cum_qty"),
            avg_px: r.get("avg_px"),
            limit_price: r.get("limit_price"),
            stop_price: r.get("stop_price"),
            synthetic: r.get("synthetic"),
            cancel_reason: r.get("cancel_reason"),
            created_at: r.get("created_at"),
            updated_at: r.get("updated_at"),
            placed_at: r.get("placed_at"),
            placed_is_first_seen: r.get("placed_is_first_seen"),
            trade_time: r.get("trade_time"),
            booked_at: r.get("created_at"),
            trade_time_estimated: r.get("trade_time_estimated"),
        })
        .collect();
    Ok(out)
}

#[utoipa::path(
    get, path = "/admin/orders", tag = "admin",
    params(BlotterFilter),
    responses((status = 200, description = "OK", body = [BlotterRow])),
    security(("bearer_token" = []))
)]
pub async fn get_orders_blotter(
    State(state): State<AppState>,
    Query(f): Query<BlotterFilter>,
) -> Result<Json<Vec<BlotterRow>>, ApiError> {
    load_blotter(&state, &f, BlotterScope::All).await.map(Json)
}

/// The caller's own blotter.
///
/// Same rows and same filters as the admin blotter, bounded to the portfolios this
/// principal may view. `principal_id` in the query string is ignored rather than
/// honoured — the authenticated identity is the only thing that decides scope, so
/// passing someone else's id does nothing.
#[utoipa::path(
    get, path = "/orders", tag = "orders",
    params(BlotterFilter),
    responses((status = 200, description = "OK", body = [BlotterRow])),
    security(("basic_auth" = []), ("bearer_token" = []))
)]
pub async fn list_orders(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Query(f): Query<BlotterFilter>,
) -> Result<Json<Vec<BlotterRow>>, ApiError> {
    let visible = |perm| authz::visible_portfolios(state.pool(), auth.principal_id, perm);
    let view_all = visible(Permission::OrdersViewAll).await.map_err(|e| internal("failed to load blotter", e))?;
    let view_own = visible(Permission::OrdersViewOwn).await.map_err(|e| internal("failed to load blotter", e))?;
    let scope = BlotterScope::Visible { principal_id: auth.principal_id, view_all, view_own };
    load_blotter(&state, &f, scope).await.map(Json)
}

// Function to issue an api error
pub(crate) fn map_rejection_to_api_error(rejection: CommandRejection) -> ApiError {
    let status = match rejection.code {
        RejectionCode::OrderAlreadyExists => StatusCode::CONFLICT,
        _ => StatusCode::BAD_REQUEST,
    };

    ApiError {
        status,
        message: rejection.message,
    }
}

pub(crate) fn parse_order_side(value: String) -> Result<OrderSide, ApiError> {
    match value.as_str() {
        "buy" => Ok(OrderSide::Buy),
        "sell" => Ok(OrderSide::Sell),
        _ => Err(ApiError {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: format!("invalid order_state side: {}", value),
        }),
    }
}

pub(crate) fn parse_order_type(value: String) -> Result<OrderType, ApiError> {
    match value.as_str() {
        "market" => Ok(OrderType::Market),
        "limit" => Ok(OrderType::Limit),
        "stop" => Ok(OrderType::Stop),
        "stop_limit" => Ok(OrderType::StopLimit),
        "trailing_stop" => Ok(OrderType::TrailingStop),
        _ => Err(ApiError {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: format!("invalid order_state order_type: {}", value),
        }),
    }
}


pub(crate) fn parse_time_in_force(value: String) -> Result<TimeInForce, ApiError> {
    match value.as_str() {
        "day" => Ok(TimeInForce::Day),
        "gtc" => Ok(TimeInForce::Gtc),
        "ioc" => Ok(TimeInForce::Ioc),
        "fok" => Ok(TimeInForce::Fok),
        _ => Err(ApiError {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: format!("invalid order_state time_in_force: {}", value),
        }),
    }
}


pub(crate) fn parse_order_status(value: String) -> Result<OrderStatus, ApiError> {
    match value.as_str() {
        "submitted" => Ok(OrderStatus::Submitted),
        "routed" => Ok(OrderStatus::Routed),
        "partially_filled" => Ok(OrderStatus::PartiallyFilled),
        "filled" => Ok(OrderStatus::Filled),
        "rejected" => Ok(OrderStatus::Rejected),
        "canceled" => Ok(OrderStatus::Canceled),
        "expired" => Ok(OrderStatus::Expired),
        "suspended" => Ok(OrderStatus::Suspended),
        "armed" => Ok(OrderStatus::Armed),
        "pending_approval" => Ok(OrderStatus::PendingApproval),
        _ => Err(ApiError {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: format!("invalid order_state status: {}", value),
        }),
    }
}

// Transform a domain event into a struct to be persisted on the db
pub(crate) fn domain_event_to_new_event(event: &OrderDomainEvent) -> Result<NewOrderEvent, ApiError> {
    let payload = serde_json::to_value(event).map_err(|err| ApiError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: format!("failed to serialize domain event: {:?}", err),
    })?;

    Ok(NewOrderEvent {
        event_id: event.event_id.clone(),
        event_type: event.event_type.as_str().to_string(),
        actor: event.actor.clone(),
        payload,
        correlation_id: None, // need to be defined
        causation_id: None,   // to be provided by the client -> why was command sent
        schema_version: 0,    // indicate the schema version of the payload
        occurred_at: event.occurred_at,
    })
}

#[derive(serde::Serialize)]
pub struct WatchlistRow {
    pub instrument_id: String,
    pub symbol: String,
    pub venue: String,
    pub name: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

#[derive(serde::Deserialize)]
pub struct AddWatchlistItem {
    pub instrument_id: String,
}

pub async fn list_watchlist(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
) -> Result<Json<Vec<WatchlistRow>>, ApiError> {
    // Joined against instrument so the trade screen can show "SYMBOL@VENUE"
    // instead of a bare numeric id — the id alone doesn't let a trader tell
    // rows apart. w.instrument_id is TEXT (see 0025_CREATE_WATCHLIST_ITEM_TABLE.sql,
    // no cross-schema FK), so it's cast to bigint on the join side rather than
    // casting i.id to text, so the instrument PK index is still usable.
    let rows = sqlx::query_as::<_, (String, String, String, String, chrono::DateTime<chrono::Utc>)>(
        "SELECT w.instrument_id, i.symbol, i.venue, i.name, w.created_at \
         FROM watchlist_item w JOIN instrument i ON i.id = w.instrument_id::bigint \
         WHERE w.principal_id = $1 ORDER BY w.created_at",
    )
    .bind(auth.principal_id)
    .fetch_all(state.pool())
    .await
    .map_err(|err| ApiError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: format!("failed to list watchlist: {err:?}"),
    })?;
    Ok(Json(
        rows.into_iter()
            .map(|(instrument_id, symbol, venue, name, created_at)| WatchlistRow {
                instrument_id,
                symbol,
                venue,
                name,
                created_at,
            })
            .collect(),
    ))
}

pub async fn add_watchlist_item(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Json(body): Json<AddWatchlistItem>,
) -> Result<StatusCode, ApiError> {
    // Parsed to i64 first so the bind compares against instrument.id natively
    // (uses the PK index) instead of casting the indexed column to text. An
    // instrument_id that doesn't even parse is the same "not found" outcome as
    // one that parses but doesn't exist.
    let Ok(parsed_id) = body.instrument_id.parse::<i64>() else {
        return Err(ApiError {
            status: StatusCode::NOT_FOUND,
            message: format!("no active instrument {}", body.instrument_id),
        });
    };

    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM instrument WHERE id = $1 AND status = 'ACTIVE')",
    )
    .bind(parsed_id)
    .fetch_one(state.pool())
    .await
    .map_err(|err| ApiError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: format!("failed to check instrument: {err:?}"),
    })?;
    if !exists {
        return Err(ApiError {
            status: StatusCode::NOT_FOUND,
            message: format!("no active instrument {}", body.instrument_id),
        });
    }

    sqlx::query(
        "INSERT INTO watchlist_item (principal_id, instrument_id) VALUES ($1, $2) \
         ON CONFLICT (principal_id, instrument_id) DO NOTHING",
    )
    .bind(auth.principal_id)
    .bind(&body.instrument_id)
    .execute(state.pool())
    .await
    .map_err(|err| ApiError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: format!("failed to add watchlist item: {err:?}"),
    })?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn remove_watchlist_item(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(instrument_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    sqlx::query("DELETE FROM watchlist_item WHERE principal_id = $1 AND instrument_id = $2")
        .bind(auth.principal_id)
        .bind(&instrument_id)
        .execute(state.pool())
        .await
        .map_err(|err| ApiError {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: format!("failed to remove watchlist item: {err:?}"),
        })?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(serde::Deserialize)]
pub struct MarksQuery {
    pub instrument_ids: String, // comma-separated, e.g. "1,2,3"
}

/// 503 while no venue calendar has ever loaded; 500 for any other DB failure.
pub(crate) fn pricing_error(err: crate::pricing::PricingError) -> ApiError {
    match err {
        crate::pricing::PricingError::CalendarsUnavailable(e) => {
            tracing::warn!(error = %e, "venue calendars have never loaded; refusing to price");
            ApiError { status: StatusCode::SERVICE_UNAVAILABLE, message: "venue calendars unavailable; try again shortly".into() }
        }
        crate::pricing::PricingError::Db(e) => internal("failed to price", e),
    }
}

/// One instrument's price as the valuation ladder sees it. `bid`/`ask`/`mid`
/// are the raw two-sided quote (None without one); `price` is what positions
/// are valued at (mid, last trade or the last official close).
#[derive(serde::Serialize, Debug)]
pub struct MarkRow {
    pub instrument_id: i64,
    pub bid: Option<f64>,
    pub ask: Option<f64>,
    pub mid: Option<f64>,
    pub price: Option<f64>,
    /// `mid`, `last` or `close`; None = no price.
    pub step: Option<&'static str>,
    /// The session's last mark after the venue closed, before its official
    /// close is stored (`step` is `last`).
    pub at_close: bool,
    pub source: Option<String>,
    pub delayed: bool,
    pub as_of: Option<DateTime<Utc>>,
    pub close_date: Option<chrono::NaiveDate>,
    pub no_price_reason: Option<String>,
    /// Official close of the previous session, from `daily_close`.
    pub prev_close: Option<f64>,
    /// `(price - prev_close) / prev_close * 100`.
    pub pct_change: Option<f64>,
}

impl MarkRow {
    fn new(instrument_id: i64, quote: Option<crate::marks::Mark>, priced: &crate::pricing::Priced) -> MarkRow {
        use crate::valuation::Valuation;
        let price = priced.price();
        let (step, at_close, source, delayed, as_of, close_date, no_price_reason) = match &priced.valuation {
            Valuation::Priced { step, source, delayed, as_of, close_date, at_close, .. } => {
                (Some(crate::pricing::step_str(*step)), *at_close, Some(source.clone()), *delayed, Some(*as_of), *close_date, None)
            }
            Valuation::NoPrice { reason } => (None, false, None, false, None, None, Some(reason.clone())),
        };
        let pct_change = match (price, priced.prev_close) {
            (Some(p), Some(prev)) if prev != 0.0 => Some((p - prev) / prev * 100.0),
            _ => None,
        };
        MarkRow {
            instrument_id,
            bid: quote.map(|m| m.bid),
            ask: quote.map(|m| m.ask),
            mid: quote.map(|m| m.mid()),
            price,
            step,
            at_close,
            source,
            delayed,
            as_of,
            close_date,
            no_price_reason,
            prev_close: priced.prev_close,
            pct_change,
        }
    }
}

pub async fn get_marks(
    State(state): State<AppState>,
    Query(query): Query<MarksQuery>,
) -> Result<Json<Vec<MarkRow>>, ApiError> {
    let ids: Vec<i64> = query
        .instrument_ids
        .split(',')
        .filter_map(|s| s.trim().parse().ok())
        .collect();
    let venues: std::collections::HashMap<i64, Option<String>> = sqlx::query_as("SELECT id, venue FROM instrument WHERE id = ANY($1)")
        .bind(&ids)
        .fetch_all(state.pool())
        .await
        .map_err(|err| internal("failed to load instruments", err))?
        .into_iter()
        .collect();
    let instruments: Vec<(i64, Option<String>)> = ids.iter().map(|id| (*id, venues.get(id).cloned().flatten())).collect();
    let priced = crate::pricing::price_all(&state, &instruments, Utc::now())
        .await
        .map_err(pricing_error)?;
    let unknown = crate::pricing::Priced {
        valuation: crate::valuation::Valuation::NoPrice { reason: "unknown instrument".into() },
        prev_close: None,
    };
    let rows = ids
        .into_iter()
        .map(|id| MarkRow::new(id, state.marks().get(id), priced.get(&id).unwrap_or(&unknown)))
        .collect();
    Ok(Json(rows))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn content_type(r: &Response) -> Option<&str> {
        r.headers().get(axum::http::header::CONTENT_TYPE).and_then(|v| v.to_str().ok())
    }

    #[tokio::test]
    async fn health_carries_the_running_version() {
        let r = health().await.into_response();
        assert_eq!(r.status(), StatusCode::OK);
        let v = r.headers().get(VERSION_HEADER).and_then(|v| v.to_str().ok());
        assert_eq!(v, Some(env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn venue_lists_its_native_order_types() {
        assert_eq!(native_order_types("BINANCE"), ["market", "limit", "stop_limit"]);
        assert!(native_order_types("NO_SUCH_BROKER").is_empty());
        assert_eq!(order_flags("HYPERLIQUID"), ["reduce_only", "post_only"]);
        assert!(order_flags("BINANCE").is_empty());
    }

    /// User text echoed into an error (e.g. a symbol) may start with '{';
    /// it must never be labelled JSON just because of that.
    #[test]
    fn a_plain_message_starting_with_a_brace_is_not_json() {
        let r = ApiError { status: StatusCode::UNPROCESSABLE_ENTITY, message: r#"{"x":1} is not tradeable on V"#.into() }
            .into_response();
        assert!(!content_type(&r).unwrap_or_default().starts_with("application/json"), "{:?}", content_type(&r));
    }

    #[tokio::test]
    async fn mfa_required_is_json_and_byte_identical() {
        let r = ApiError::mfa_required().into_response();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        assert_eq!(content_type(&r), Some("application/json"));
        let body = axum::body::to_bytes(r.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], crate::authz::MFA_REQUIRED_BODY.as_bytes());
    }

    #[test]
    fn not_tradeable_wins_over_every_other_reason() {
        let (eligible, reason) = classify_venue(false, Some("ACTIVE"), true);
        assert!(!eligible);
        assert_eq!(reason, Some("not tradeable on this broker"));
    }

    #[test]
    fn missing_connection_is_the_same_as_inactive() {
        let (eligible, reason) = classify_venue(true, None, true);
        assert!(!eligible);
        assert_eq!(reason, Some("broker connection is not active"));
    }

    #[test]
    fn inactive_connection_beats_missing_account() {
        let (eligible, reason) = classify_venue(true, Some("SUSPENDED"), false);
        assert!(!eligible);
        assert_eq!(reason, Some("broker connection is not active"));
    }

    #[test]
    fn no_account_is_the_last_reason_checked() {
        let (eligible, reason) = classify_venue(true, Some("ACTIVE"), false);
        assert!(!eligible);
        assert_eq!(reason, Some("no account on this connection for this portfolio"));
    }

    #[test]
    fn everything_present_is_eligible_with_no_reason() {
        let (eligible, reason) = classify_venue(true, Some("ACTIVE"), true);
        assert!(eligible);
        assert_eq!(reason, None);
    }

    /// The case the shorthand exists for: an OSI symbol qualified by its venue.
    #[test]
    fn splits_symbol_at_venue() {
        assert_eq!(
            split_symbol_at_venue("SPY260918C00770000@OPRA"),
            Some(("SPY260918C00770000", "OPRA"))
        );
        assert_eq!(split_symbol_at_venue("AAPL@XNAS"), Some(("AAPL", "XNAS")));
    }

    /// No `@` means the whole string is the symbol — the caller either qualified it
    /// with the `venue` field or is relying on it being unique.
    #[test]
    fn unqualified_symbol_does_not_split() {
        assert_eq!(split_symbol_at_venue("SPY260918C00770000"), None);
        assert_eq!(split_symbol_at_venue("BTCUSDT"), None);
    }

    /// Splitting on the *last* `@` keeps a symbol that itself contains one reachable:
    /// no venue code contains `@`, so the trailing segment is always the venue.
    #[test]
    fn splits_on_the_last_at() {
        assert_eq!(split_symbol_at_venue("WEIRD@SYM@XNAS"), Some(("WEIRD@SYM", "XNAS")));
    }

    /// A dangling `@` names neither a symbol nor a venue. Declining here means the
    /// caller gets "one of instrument_id or symbol is required" or a not-found, rather
    /// than a lookup on an empty string.
    #[test]
    fn declines_half_empty_forms() {
        assert_eq!(split_symbol_at_venue("@OPRA"), None);
        assert_eq!(split_symbol_at_venue("SPY@"), None);
        assert_eq!(split_symbol_at_venue("@"), None);
    }

    /// Each access pairs a whole-portfolio permission with an own-orders one.
    #[test]
    fn order_access_maps_to_any_and_own_permissions() {
        assert_eq!(
            OrderAccess::View.permissions(),
            (Permission::OrdersViewAll, Permission::OrdersViewOwn)
        );
        assert_eq!(
            OrderAccess::Cancel.permissions(),
            (Permission::OrdersCancelAny, Permission::OrdersCancelOwn)
        );
    }

    /// An authenticated command is attributed to whoever sent it — the whole
    /// point of carrying `principal_code` on `AuthContext`.
    #[test]
    fn an_authenticated_command_is_attributed_to_whoever_sent_it() {
        let auth = AuthContext::machine(Uuid::nil(), "jane.doe".to_string());

        assert_eq!(actor_for(&auth), "jane.doe");
    }

    /// The test above pins `actor_for` in isolation, which is not the property
    /// that matters: a call site quietly reverting to the literal `"oms"` would
    /// compile and keep it green. This one submits a real order through
    /// `orders_submit` and reads `actor` back out of `order_event`.
    ///
    /// The principal code is deliberately longer than 30 characters, because
    /// `order_event.actor` was `VARCHAR(30)` — this test fails with Postgres
    /// 22001 against the pre-migration schema, which is exactly the defect it
    /// exists to catch (see 0024_ALTER_ORDER_EVENT_WIDEN_ACTOR.sql).
    ///
    /// No broker adapter is registered, so the submit returns 503 at the
    /// routing step — *after* TX1 has committed `OrderSubmitted`, which is the
    /// row being asserted on. Rows are left behind (order_event is append-only,
    /// guarded by an ON DELETE trigger), so every seeded code is suffixed with
    /// a fresh UUID the way `sessions.rs`'s Postgres tests do.
    ///
    /// Run with: cargo test -- --ignored
    /// Requires: a live, migrated Postgres reachable through OMS_TEST_DATABASE_URL (a disposable database).
    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn a_submitted_order_records_the_principal_that_sent_it() {
        use crate::app_state::AppState;
        use gateway::adapter::BrokerRegistry;
        use gateway::stream_health::StreamHealthRegistry;

        let pool = test_pool().await;
        let suffix = Uuid::new_v4();

        let (principal_id, principal_code) = seed_principal(&pool, "audit-actor-call-site-test").await;
        assert!(
            principal_code.len() > 30,
            "the code must exceed the old VARCHAR(30) to catch C1, got {} chars",
            principal_code.len()
        );

        // Reference data the instrument FKs into. Taken from whatever the
        // database already holds rather than hard-coded, so the test does not
        // depend on one particular MIC or currency having been seeded.
        let venue: String = sqlx::query_scalar("SELECT code FROM venue ORDER BY code LIMIT 1")
            .fetch_one(&pool)
            .await
            .expect("a seeded venue");
        let currency: String = sqlx::query_scalar("SELECT code FROM currency ORDER BY code LIMIT 1")
            .fetch_one(&pool)
            .await
            .expect("a seeded currency");

        let instrument_id: i64 = sqlx::query_scalar(
            "INSERT INTO instrument \
                 (symbol, venue, name, asset_class, instrument_class, currency, status, \
                  price_precision, price_increment) \
             VALUES ($1, $2, 'Actor attribution test instrument', 'EQUITY', 'SPOT', $3, 'ACTIVE', 2, 0.01) \
             RETURNING id",
        )
        .bind(format!("ACTOR{}", suffix.simple()))
        .bind(&venue)
        .bind(&currency)
        .fetch_one(&pool)
        .await
        .expect("seed instrument");

        // A broker code no adapter is ever registered under, so routing fails
        // predictably at `registry().get(...)` instead of reaching a network.
        let broker_code = format!("ACTORTEST{}", suffix.simple());
        let connection_code = format!("actor-test-conn-{suffix}");
        sqlx::query(
            "INSERT INTO broker_connection (code, broker_code, environment, status) \
             VALUES ($1, $2, 'PAPER', 'ACTIVE')",
        )
        .bind(&connection_code)
        .bind(&broker_code)
        .execute(&pool)
        .await
        .expect("seed broker_connection");

        sqlx::query(
            "INSERT INTO broker_instrument (instrument_id, broker_code, broker_symbol, is_tradeable) \
             VALUES ($1, $2, $3, true)",
        )
        .bind(instrument_id)
        .bind(&broker_code)
        .bind(format!("ACTOR{}", suffix.simple()))
        .execute(&pool)
        .await
        .expect("seed broker_instrument");

        let account_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO account (id, code, broker_connection_code, external_account_ref, status) \
             VALUES ($1, $2, $3, $4, 'ACTIVE')",
        )
        .bind(account_id)
        .bind(format!("actor-test-account-{suffix}"))
        .bind(&connection_code)
        .bind(format!("EXT-{suffix}"))
        .execute(&pool)
        .await
        .expect("seed account");

        let portfolio_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO portfolio (id, code, name, status) \
             VALUES ($1, $2, 'Actor attribution test portfolio', 'ACTIVE')",
        )
        .bind(portfolio_id)
        .bind(format!("actor-test-portfolio-{suffix}"))
        .execute(&pool)
        .await
        .expect("seed portfolio");
        crate::order_entry::tests::grant_venues(&pool, portfolio_id, &[&connection_code]).await;

        sqlx::query(
            "INSERT INTO principal_portfolio_grant (id, principal_id, portfolio_id, can_trade) \
             VALUES ($1, $2, $3, true)",
        )
        .bind(Uuid::new_v4())
        .bind(principal_id)
        .bind(portfolio_id)
        .execute(&pool)
        .await
        .expect("seed grant");

        // ── the real order path ──────────────────────────────────────────────
        let state = AppState::new(
            pool.clone(),
            BrokerRegistry::new(), // empty: nothing can route
            StreamHealthRegistry::new(),
            crate::event_bus::EventBus::new(),
            gateway::contract::EngineHandle::new().0,
            std::sync::Arc::new(gateway::md::MarketDataGateway::new(StreamHealthRegistry::new()).0),
            crate::sessions::SessionConfig {
                cookie_policy: crate::sessions::cookie_policy("localhost:3001", None),
                ttl: crate::sessions::SessionTtl::default(),
                public_base_url: None,
            },
        );

        let order_id = Uuid::new_v4();
        let request = SubmitOrderRequest {
            order_id: order_id.to_string(),
            client_order_id: format!("actor-test-{suffix}"),
            portfolio_id: portfolio_id.to_string(),
            account_id: None,
            instrument_id: Some(instrument_id.to_string()),
            symbol: None,
            venue: None,
            side: OrderSide::Buy,
            order_type: OrderType::Market,
            time_in_force: TimeInForce::Day,
            limit_price: None,
            stop_price: None,
            trail_amount: None,
            trail_percent: None,
            quantity: 1.0,
            contingency: None,
            allocation: None,
            algo: None,
            reduce_only: false,
            post_only: false,
        };

        let auth = AuthContext::machine(principal_id, principal_code.clone());

        let outcome = orders_submit(State(state), Extension(auth), Json(request)).await;

        let err = outcome
            .err()
            .expect("no adapter is registered, so the routing step must fail");
        assert_eq!(
            err.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "expected the no-adapter failure, got: {}",
            err.message
        );

        // The point of the test: what the call site actually stamped.
        let actors: Vec<String> = sqlx::query_scalar(
            "SELECT actor FROM order_event WHERE order_id = $1 ORDER BY version",
        )
        .bind(order_id)
        .fetch_all(&pool)
        .await
        .expect("read back the audit trail");

        assert_eq!(
            actors,
            vec![principal_code.clone()],
            "the OrderSubmitted event must name the principal, not 'oms'"
        );
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn an_account_from_another_portfolio_is_rejected() {
        let pool = test_pool().await;
        let (principal_id, principal_code) = seed_principal(&pool, "ownership-test").await;

        let venue: String = sqlx::query_scalar("SELECT code FROM venue ORDER BY code LIMIT 1")
            .fetch_one(&pool)
            .await
            .expect("a seeded venue");
        let currency: String = sqlx::query_scalar("SELECT code FROM currency ORDER BY code LIMIT 1")
            .fetch_one(&pool)
            .await
            .expect("a seeded currency");
        let symbol = format!("OWNERTEST{}", Uuid::new_v4().simple());
        let instrument_id: i64 = sqlx::query_scalar(
            "INSERT INTO instrument \
                 (symbol, venue, name, asset_class, instrument_class, currency, status, \
                  price_precision, price_increment) \
             VALUES ($1, $2, 'Ownership test instrument', 'EQUITY', 'SPOT', $3, 'ACTIVE', 2, 0.01) \
             RETURNING id",
        )
        .bind(&symbol)
        .bind(&venue)
        .bind(&currency)
        .fetch_one(&pool)
        .await
        .expect("seed instrument");

        let broker_code = format!("OWNERTEST{}", Uuid::new_v4().simple());
        let conn_code = format!("owner-test-conn-{}", Uuid::new_v4());
        sqlx::query("INSERT INTO broker_connection (code, broker_code, environment, status) VALUES ($1, $2, 'PAPER', 'ACTIVE')")
            .bind(&conn_code)
            .bind(&broker_code)
            .execute(&pool)
            .await
            .expect("seed broker_connection");
        sqlx::query("INSERT INTO broker_instrument (instrument_id, broker_code, broker_symbol, is_tradeable) VALUES ($1, $2, $3, true)")
            .bind(instrument_id)
            .bind(&broker_code)
            .bind(&symbol)
            .execute(&pool)
            .await
            .expect("seed broker_instrument");

        // Portfolio A owns account_a.
        let portfolio_a = Uuid::new_v4();
        sqlx::query("INSERT INTO portfolio (id, code, name, status) VALUES ($1, $2, 'Portfolio A', 'ACTIVE')")
            .bind(portfolio_a)
            .bind(format!("owner-test-a-{portfolio_a}"))
            .execute(&pool)
            .await
            .expect("seed portfolio a");
        let account_a = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO account (id, code, broker_connection_code, external_account_ref, status, portfolio_id) \
             VALUES ($1, $2, $3, 'EXT-A', 'ACTIVE', $4)",
        )
        .bind(account_a)
        .bind(format!("owner-test-account-a-{account_a}"))
        .bind(&conn_code)
        .bind(portfolio_a)
        .execute(&pool)
        .await
        .expect("seed account a");

        // Portfolio B is the one on the request, with a grant to trade — but the
        // request names portfolio A's account.
        let portfolio_b = Uuid::new_v4();
        sqlx::query("INSERT INTO portfolio (id, code, name, status) VALUES ($1, $2, 'Portfolio B', 'ACTIVE')")
            .bind(portfolio_b)
            .bind(format!("owner-test-b-{portfolio_b}"))
            .execute(&pool)
            .await
            .expect("seed portfolio b");
        sqlx::query(
            "INSERT INTO principal_portfolio_grant (id, principal_id, portfolio_id, can_trade) VALUES ($1, $2, $3, true)",
        )
        .bind(Uuid::new_v4())
        .bind(principal_id)
        .bind(portfolio_b)
        .execute(&pool)
        .await
        .expect("seed grant");
        // B is granted the same venue: the account is still A's, not B's.
        crate::order_entry::tests::grant_venues(&pool, portfolio_b, &[&conn_code]).await;

        let state = test_app_state(pool);
        let _ = principal_code; // unused here; kept for symmetry with other tests' destructuring

        let request = SubmitOrderRequest {
            order_id: Uuid::new_v4().to_string(),
            client_order_id: "ownership-test-1".to_string(),
            portfolio_id: portfolio_b.to_string(),
            account_id: Some(account_a.to_string()),
            instrument_id: Some(instrument_id.to_string()),
            symbol: None,
            venue: None,
            side: OrderSide::Buy,
            order_type: OrderType::Market,
            time_in_force: TimeInForce::Day,
            limit_price: None,
            stop_price: None,
            trail_amount: None,
            trail_percent: None,
            quantity: 1.0,
            contingency: None,
            allocation: None,
            algo: None,
            reduce_only: false,
            post_only: false,
        };

        let result = orders_submit(
            State(state),
            Extension(AuthContext::machine(principal_id, "irrelevant".to_string())),
            Json(request),
        )
        .await;

        assert!(result.is_err());
        let err = result.err().unwrap();
        assert_eq!(
            err.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "expected rejection for cross-portfolio account, got: {}",
            err.message
        );
        assert_eq!(err.message, "venue not granted to this portfolio");
    }

    /// Omitting `account_id` routes through the portfolio's single granted
    /// venue; with no adapter registered the failure is the routing one (503),
    /// not a grant refusal.
    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn omitting_account_id_routes_to_the_granted_venue() {
        let pool = test_pool().await;
        let (principal_id, principal_code) = seed_principal(&pool, "default-account-test").await;
        let instrument_id = seed_instrument(&pool, "DEFACCT").await;

        let broker_code = format!("DEFACCT{}", Uuid::new_v4().simple());
        let conn_code = format!("defacct-test-conn-{}", Uuid::new_v4());
        sqlx::query("INSERT INTO broker_connection (code, broker_code, environment, status) VALUES ($1, $2, 'PAPER', 'ACTIVE')")
            .bind(&conn_code)
            .bind(&broker_code)
            .execute(&pool)
            .await
            .expect("seed broker_connection");
        sqlx::query("INSERT INTO broker_instrument (instrument_id, broker_code, broker_symbol, is_tradeable) VALUES ($1, $2, 'DEFACCT', true)")
            .bind(instrument_id)
            .bind(&broker_code)
            .execute(&pool)
            .await
            .expect("seed broker_instrument");

        let account_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO account (id, code, broker_connection_code, external_account_ref, status) \
             VALUES ($1, $2, $3, 'EXT-DEFAULT', 'ACTIVE')",
        )
        .bind(account_id)
        .bind(format!("defacct-test-account-{account_id}"))
        .bind(&conn_code)
        .execute(&pool)
        .await
        .expect("seed account");

        let portfolio_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO portfolio (id, code, name, status) \
             VALUES ($1, $2, 'Default account test portfolio', 'ACTIVE')",
        )
        .bind(portfolio_id)
        .bind(format!("defacct-test-portfolio-{portfolio_id}"))
        .execute(&pool)
        .await
        .expect("seed portfolio");
        crate::order_entry::tests::grant_venues(&pool, portfolio_id, &[&conn_code]).await;

        sqlx::query(
            "INSERT INTO principal_portfolio_grant (id, principal_id, portfolio_id, can_trade) VALUES ($1, $2, $3, true)",
        )
        .bind(Uuid::new_v4())
        .bind(principal_id)
        .bind(portfolio_id)
        .execute(&pool)
        .await
        .expect("seed grant");

        let state = test_app_state(pool);
        let auth = AuthContext::machine(principal_id, principal_code);

        let request = SubmitOrderRequest {
            order_id: Uuid::new_v4().to_string(),
            client_order_id: "default-account-test-1".to_string(),
            portfolio_id: portfolio_id.to_string(),
            account_id: None,
            instrument_id: Some(instrument_id.to_string()),
            symbol: None,
            venue: None,
            side: OrderSide::Buy,
            order_type: OrderType::Market,
            time_in_force: TimeInForce::Day,
            limit_price: None,
            stop_price: None,
            trail_amount: None,
            trail_percent: None,
            quantity: 1.0,
            contingency: None,
            allocation: None,
            algo: None,
            reduce_only: false,
            post_only: false,
        };

        let result = orders_submit(State(state), Extension(auth), Json(request)).await;

        let err = result.err().expect("no adapter is registered, so routing must fail");
        assert_eq!(
            err.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "expected the no-adapter routing failure, got: {}",
            err.message
        );
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn watchlist_add_list_remove_round_trips() {
        let pool = test_pool().await;
        let (principal_id, principal_code) = seed_principal(&pool, "watch-roundtrip").await;
        let instrument_id = seed_instrument(&pool, "RT").await.to_string();
        let state = test_app_state(pool);
        let auth = AuthContext::machine(principal_id, principal_code);

        add_watchlist_item(
            State(state.clone()),
            Extension(auth.clone()),
            Json(AddWatchlistItem { instrument_id: instrument_id.clone() }),
        )
        .await
        .expect("add should succeed");

        let listed = list_watchlist(State(state.clone()), Extension(auth.clone()))
            .await
            .expect("list should succeed")
            .0;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].instrument_id, instrument_id);

        remove_watchlist_item(State(state.clone()), Extension(auth.clone()), Path(instrument_id.clone()))
            .await
            .expect("remove should succeed");

        let listed = list_watchlist(State(state), Extension(auth)).await.expect("list should succeed").0;
        assert!(listed.is_empty());
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn adding_a_nonexistent_instrument_is_404() {
        let pool = test_pool().await;
        let (principal_id, principal_code) = seed_principal(&pool, "watch-404").await;
        let state = test_app_state(pool);
        let auth = AuthContext::machine(principal_id, principal_code);

        let result = add_watchlist_item(
            State(state),
            Extension(auth),
            Json(AddWatchlistItem { instrument_id: "999999999".to_string() }),
        )
        .await;

        assert!(matches!(result, Err(ApiError { status: StatusCode::NOT_FOUND, .. })));
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn adding_the_same_instrument_twice_is_idempotent_not_an_error() {
        let pool = test_pool().await;
        let (principal_id, principal_code) = seed_principal(&pool, "watch-dup").await;
        let instrument_id = seed_instrument(&pool, "DUP").await.to_string();
        let state = test_app_state(pool);
        let auth = AuthContext::machine(principal_id, principal_code);

        add_watchlist_item(State(state.clone()), Extension(auth.clone()), Json(AddWatchlistItem { instrument_id: instrument_id.clone() }))
            .await
            .expect("first add succeeds");
        add_watchlist_item(State(state), Extension(auth), Json(AddWatchlistItem { instrument_id }))
            .await
            .expect("second add is idempotent, not an error");
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn one_principal_cannot_see_or_remove_anothers_watchlist_item() {
        let pool = test_pool().await;
        let (principal_a, code_a) = seed_principal(&pool, "watch-a").await;
        let (principal_b, code_b) = seed_principal(&pool, "watch-b").await;
        let instrument_id = seed_instrument(&pool, "XOWN").await.to_string();
        let state = test_app_state(pool);

        add_watchlist_item(
            State(state.clone()),
            Extension(AuthContext::machine(principal_a, code_a.clone())),
            Json(AddWatchlistItem { instrument_id: instrument_id.clone() }),
        )
        .await
        .expect("a adds");

        let b_list = list_watchlist(
            State(state.clone()),
            Extension(AuthContext::machine(principal_b, code_b.clone())),
        )
        .await
        .expect("list succeeds")
        .0;
        assert!(b_list.is_empty(), "b must not see a's watchlist item");

        // b's delete of an item that exists (for a, not b) must not error — it's
        // scoped to b's own rows, so it's a no-op, and a's row survives.
        remove_watchlist_item(
            State(state.clone()),
            Extension(AuthContext::machine(principal_b, code_b)),
            Path(instrument_id.clone()),
        )
        .await
        .expect("no-op delete still succeeds");
        let a_list = list_watchlist(
            State(state),
            Extension(AuthContext::machine(principal_a, code_a)),
        )
        .await
        .expect("list succeeds")
        .0;
        assert_eq!(a_list.len(), 1, "a's item must survive b's no-op delete");
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn marks_returns_null_fields_for_unpriced_instruments_not_zero() {
        let pool = test_pool().await;
        let instrument_id = seed_instrument(&pool, "UNPRICED").await;
        let state = test_app_state(pool);
        // Deliberately: no MarkStore.set and no stored close for this id.

        let result = get_marks(State(state), Query(MarksQuery { instrument_ids: instrument_id.to_string() }))
            .await
            .expect("should succeed even with nothing priced")
            .0;

        assert_eq!(result.len(), 1);
        assert!(result[0].bid.is_none());
        assert!(result[0].prev_close.is_none());
        assert!(result[0].price.is_none() && result[0].step.is_none());
        assert!(result[0].no_price_reason.is_some());
    }

    /// The previous-session close comes from `daily_close`, whether or not a
    /// live mark exists; with no quote, the latest close is also the price.
    /// (On a 24/7 venue, or one in session, that close is the baseline itself.)
    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn marks_reports_prev_close_with_no_live_mark() {
        let pool = test_pool().await;
        let instrument_id = seed_instrument(&pool, "NOMARK").await;
        let (venue, cal) = venue_calendar_of(&pool, instrument_id).await;
        let now = Utc::now();
        let last = crate::closes::closed_session(cal.as_ref(), now, chrono::Duration::zero()).unwrap();
        let prev = crate::pricing::previous_session(cal.as_ref(), now).unwrap();
        insert_close(&pool, instrument_id, prev, 100.0).await;
        if last != prev {
            insert_close(&pool, instrument_id, last, 110.0).await;
        }
        let state = test_app_state(pool);
        // Deliberately: no MarkStore.set for this id.

        let result = get_marks(State(state), Query(MarksQuery { instrument_ids: instrument_id.to_string() }))
            .await
            .expect("should succeed with only a stored close")
            .0;

        assert_eq!(result.len(), 1, "{venue:?}");
        let row = &result[0];
        assert!(row.bid.is_none() && row.ask.is_none() && row.mid.is_none());
        assert_eq!(row.step, Some("close"));
        assert_eq!(row.close_date, Some(last));
        if last != prev {
            // venue closed: the last session's close against the one before
            assert_eq!((row.price, row.prev_close), (Some(110.0), Some(100.0)));
            assert!((row.pct_change.unwrap() - 10.0).abs() < 1e-9);
        } else {
            // venue open, no quote: valued at the baseline itself, so no day change
            assert_eq!((row.price, row.prev_close, row.pct_change), (Some(100.0), None, None));
        }
    }

    /// Valued at the baseline's own close (today's not stored yet): no change, not 0%.
    #[test]
    fn a_close_no_newer_than_the_baseline_has_no_pct_change() {
        use crate::valuation::{Step, Valuation};
        let d = chrono::NaiveDate::from_ymd_opt(2026, 11, 30).unwrap();
        let priced = crate::pricing::Priced {
            valuation: Valuation::Priced { price: 100.0, step: Step::Close, source: "T".into(), delayed: false, as_of: Utc::now(), close_date: Some(d), at_close: false },
            prev_close: None,
        };
        let row = MarkRow::new(1, None, &priced);
        assert_eq!((row.price, row.prev_close, row.pct_change), (Some(100.0), None, None));
    }

    /// With no calendar ever loaded, pricing answers 503, not 500.
    #[test]
    fn unavailable_calendars_are_a_503() {
        let e = pricing_error(crate::pricing::PricingError::CalendarsUnavailable(sqlx::Error::PoolTimedOut));
        assert_eq!(e.status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(e.message.contains("venue calendars unavailable"));
        let e = pricing_error(crate::pricing::PricingError::Db(sqlx::Error::PoolTimedOut));
        assert_eq!(e.status, StatusCode::INTERNAL_SERVER_ERROR);
    }

    /// A held position with no quote is valued at the latest stored close and
    /// says so; totals count it as priced.
    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn positions_are_valued_from_the_stored_close() {
        let pool = test_pool().await;
        let (principal_id, _) = seed_principal(&pool, "pos-close").await;
        let instrument_id = seed_instrument(&pool, "POSCLOSE").await;
        let order = seed_order_state(&pool, principal_id, instrument_id, "pos-close").await;
        let portfolio_id: Uuid = sqlx::query_scalar("SELECT portfolio_id FROM order_state WHERE order_id = $1")
            .bind(order).fetch_one(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO position (portfolio_id, instrument_id, net_qty, avg_cost, realized_pnl) \
             VALUES ($1, $2, 2, 10, 0), ($1, '999999998', 1, 10, 0)",
        )
        .bind(portfolio_id).bind(instrument_id.to_string())
        .execute(&pool).await.unwrap();
        let (_, cal) = venue_calendar_of(&pool, instrument_id).await;
        let last = crate::closes::closed_session(cal.as_ref(), Utc::now(), chrono::Duration::zero()).unwrap();
        insert_close(&pool, instrument_id, last, 12.5).await;

        let state = test_app_state(pool);
        let rows = load_positions(&state, portfolio_id).await.expect("positions").positions;
        let p = rows.iter().find(|p| p.instrument_id == instrument_id.to_string()).unwrap();
        assert_eq!(p.marked.mark, Some(12.5));
        assert_eq!(p.marked.market_value, Some(25.0));
        assert_eq!(p.market_value.as_ref().map(|m| m.amount), Some(25.0));
        assert_eq!(p.marked.mark_step.as_deref(), Some("close"));
        assert_eq!(p.marked.mark_close_date, Some(last));
        let orphan = rows.iter().find(|p| p.instrument_id == "999999998").unwrap();
        assert!(orphan.marked.mark.is_none() && orphan.marked.no_price_reason.is_some());
        let t = totals(&rows, None);
        assert_eq!((t.positions, t.unpriced), (2, 1));
        assert!(p.market_value.as_ref().unwrap().base.is_none(), "no base currency, no base amount");

        // With the instrument's own currency as base, amounts convert at 1.
        let ccy: String = sqlx::query_scalar("SELECT currency FROM instrument WHERE id = $1")
            .bind(instrument_id).fetch_one(state.pool()).await.unwrap();
        sqlx::query("UPDATE portfolio SET base_currency = $2 WHERE id = $1")
            .bind(portfolio_id).bind(&ccy).execute(state.pool()).await.unwrap();
        let book = load_positions(&state, portfolio_id).await.expect("positions");
        assert_eq!(book.base_currency.as_deref(), Some(ccy.as_str()));
        let p = book.positions.iter().find(|p| p.instrument_id == instrument_id.to_string()).unwrap();
        let base = p.market_value.as_ref().unwrap().base.as_ref().unwrap();
        assert_eq!((base.amount, base.currency.as_str(), base.rate), (25.0, ccy.as_str(), 1.0));
        let t = totals(&book.positions, book.base_currency.as_deref()).base.unwrap();
        assert_eq!((t.market_value, t.value_missing), (25.0, 1));

        // A base currency with no priced pair into it: nothing converts, and
        // the totals say so rather than add the amount anyway.
        let other: String = sqlx::query_scalar("SELECT code FROM currency WHERE code <> $1 ORDER BY code DESC LIMIT 1")
            .bind(&ccy).fetch_one(state.pool()).await.unwrap();
        sqlx::query("UPDATE portfolio SET base_currency = $2 WHERE id = $1")
            .bind(portfolio_id).bind(&other).execute(state.pool()).await.unwrap();
        let book = load_positions(&state, portfolio_id).await.expect("positions");
        let p = book.positions.iter().find(|p| p.instrument_id == instrument_id.to_string()).unwrap();
        assert!(p.market_value.as_ref().unwrap().base.is_none());
        let t = totals(&book.positions, book.base_currency.as_deref()).base.unwrap();
        assert_eq!((t.market_value, t.value_missing, t.unconverted), (0.0, 2, 1));
    }

    async fn venue_calendar_of(pool: &sqlx::PgPool, instrument_id: i64) -> (Option<String>, Option<crate::venue_calendar::VenueCalendar>) {
        let venue: Option<String> = sqlx::query_scalar("SELECT venue FROM instrument WHERE id = $1")
            .bind(instrument_id).fetch_one(pool).await.unwrap();
        let cals = crate::venue_calendar::load_all(pool).await.unwrap();
        let cal = venue.as_deref().and_then(|v| cals.get(v)).cloned();
        (venue, cal)
    }

    async fn insert_close(pool: &sqlx::PgPool, instrument_id: i64, session: chrono::NaiveDate, price: f64) {
        sqlx::query(
            "INSERT INTO daily_close (instrument_id, session_date, price, kind, source) \
             VALUES ($1, $2, $3::float8::numeric, 'official_close', 'TEST')",
        )
        .bind(instrument_id).bind(session).bind(price)
        .execute(pool).await.unwrap();
    }

    // ── test plumbing ────────────────────────────────────────────────────────
    // Copied from `sessions.rs`'s test module, for the same reasons given there.

    /// `main` loads .env before resolving config; a test binary does not, so
    /// without this the test resolves a different database than the server runs
    /// against. The `oms` role carries `search_path = oms, public`
    /// (db/access/roles.sql); these are the admin credentials, so set it here.
    pub(crate) async fn test_pool() -> sqlx::PgPool {
        crate::strategies::test_support::dev_pool().await
    }

    /// `principal.code` is `UNIQUE` and these tests leave their rows behind, so
    /// the code is suffixed with the row's own id — which is also what pushes it
    /// past 30 characters.
    pub(crate) async fn seed_principal(pool: &sqlx::PgPool, code: &str) -> (Uuid, String) {
        let id = Uuid::new_v4();
        let code = format!("{code}-{id}");
        sqlx::query(
            "INSERT INTO principal (id, code, principal_type, display_name, status) \
             VALUES ($1, $2, 'HUMAN', $2, 'ACTIVE')",
        )
        .bind(id)
        .bind(&code)
        .execute(pool)
        .await
        .expect("seed principal");
        // as migration 0051 did for every existing person
        sqlx::query("INSERT INTO principal_role (principal_id, role_code) VALUES ($1, 'trader')")
            .bind(id)
            .execute(pool)
            .await
            .expect("seed role");
        (id, code)
    }

    pub(crate) async fn seed_instrument(pool: &sqlx::PgPool, symbol_suffix: &str) -> i64 {
        let venue: String = sqlx::query_scalar("SELECT code FROM venue ORDER BY code LIMIT 1")
            .fetch_one(pool)
            .await
            .expect("a seeded venue");
        let currency: String = sqlx::query_scalar("SELECT code FROM currency ORDER BY code LIMIT 1")
            .fetch_one(pool)
            .await
            .expect("a seeded currency");
        sqlx::query_scalar(
            "INSERT INTO instrument \
                 (symbol, venue, name, asset_class, instrument_class, currency, status, \
                  price_precision, price_increment) \
             VALUES ($1, $2, 'Watchlist test instrument', 'EQUITY', 'SPOT', $3, 'ACTIVE', 2, 0.01) \
             RETURNING id",
        )
        .bind(format!("WATCH{symbol_suffix}{}", Uuid::new_v4().simple()))
        .bind(&venue)
        .bind(&currency)
        .fetch_one(pool)
        .await
        .expect("seed instrument")
    }

    /// Minimal order_state row plus the portfolio/broker_connection/account it
    /// references — nothing here is seeded elsewhere in this file, since
    /// load_blotter has had no tests of its own until now. Returns the new
    /// order's id.
    pub(crate) async fn seed_order_state(
        pool: &sqlx::PgPool,
        principal_id: Uuid,
        instrument_id: i64,
        client_order_id: &str,
    ) -> Uuid {
        let unique = &uuid::Uuid::new_v4().to_string()[..8];

        let portfolio_id = Uuid::new_v4();
        sqlx::query("INSERT INTO portfolio (id, code, name, status) VALUES ($1, $2, $2, 'ACTIVE')")
            .bind(portfolio_id)
            .bind(format!("ZZPORT{unique}"))
            .execute(pool)
            .await
            .expect("seed portfolio");

        let broker_code = format!("ZZBROKER{unique}");
        sqlx::query(
            "INSERT INTO broker_connection (code, broker_code, environment, status) \
             VALUES ($1, $1, 'PAPER', 'ACTIVE')",
        )
        .bind(&broker_code)
        .execute(pool)
        .await
        .expect("seed broker_connection");

        let account_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO account (id, code, broker_connection_code, external_account_ref, status) \
             VALUES ($1, $2, $3, $2, 'ACTIVE')",
        )
        .bind(account_id)
        .bind(format!("ZZACCT{unique}"))
        .bind(&broker_code)
        .execute(pool)
        .await
        .expect("seed account");

        let order_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO order_state \
                (order_id, client_order_id, principal_id, portfolio_id, account_id, \
                 broker_connection_code, instrument_id, side, order_type, time_in_force, \
                 original_qty, leaves_qty, cum_qty, status, version) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, 'buy', 'market', 'day', 1, 1, 0, 'submitted', 1)",
        )
        .bind(order_id)
        .bind(client_order_id)
        .bind(principal_id)
        .bind(portfolio_id)
        .bind(account_id)
        .bind(&broker_code)
        .bind(instrument_id.to_string())
        .execute(pool)
        .await
        .expect("seed order_state");

        order_id
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn client_order_id_is_returned_and_filterable() {
        let pool = test_pool().await;
        let (principal_id, _) = seed_principal(&pool, "blotter-tag").await;
        let instrument_id = seed_instrument(&pool, "BLOTTAG").await;
        let tag = format!("combo-{}", &uuid::Uuid::new_v4().to_string()[..8]);
        let tagged = seed_order_state(&pool, principal_id, instrument_id, &tag).await;
        // An order NOT sharing the tag must not show up when filtering by it.
        seed_order_state(&pool, principal_id, instrument_id, "solo-order").await;

        let state = test_app_state(pool);
        let filter = BlotterFilter {
            status: None,
            portfolio_id: None,
            instrument_id: None,
            principal_id: None,
            broker_connection_code: None,
            side: None,
            since: None,
            until: None,
            limit: None,
            offset: None,
            client_order_id: Some(tag.clone()),
        };
        let rows = load_blotter(&state, &filter, BlotterScope::All).await.expect("load blotter");

        assert_eq!(rows.len(), 1, "only the tagged order must come back");
        assert_eq!(rows[0].order_id, tagged);
        assert_eq!(rows[0].client_order_id, tag);
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn client_order_id_filter_with_no_match_returns_empty_not_an_error() {
        let pool = test_pool().await;
        let state = test_app_state(pool);
        let filter = BlotterFilter {
            status: None,
            portfolio_id: None,
            instrument_id: None,
            principal_id: None,
            broker_connection_code: None,
            side: None,
            since: None,
            until: None,
            limit: None,
            offset: None,
            client_order_id: Some("no-such-tag-anywhere".to_string()),
        };
        let rows = load_blotter(&state, &filter, BlotterScope::All).await.expect("load blotter");
        assert!(rows.is_empty());
    }

    fn no_filter(client_order_id: Option<String>) -> BlotterFilter {
        BlotterFilter {
            status: None, portfolio_id: None, instrument_id: None, principal_id: None,
            broker_connection_code: None, side: None, since: None, until: None,
            limit: None, offset: None, client_order_id,
        }
    }

    async fn set_times(
        pool: &sqlx::PgPool,
        order_id: Uuid,
        created: &str,
        trade: Option<&str>,
        venue_created: Option<&str>,
        origin: &str,
    ) {
        sqlx::query(
            "UPDATE order_state SET created_at = $2::timestamptz, last_trade_at = $3::timestamptz,              venue_created_at = $4::timestamptz, origin = $5 WHERE order_id = $1",
        )
        .bind(order_id).bind(created).bind(trade).bind(venue_created).bind(origin)
        .execute(pool).await.expect("set times");
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn orders_list_returns_trade_times_sorted() {
        let pool = test_pool().await;
        let (principal_id, _) = seed_principal(&pool, "blotter-times").await;
        let instrument_id = seed_instrument(&pool, "BLOTTIME").await;
        let tag = format!("tt-{}", &Uuid::new_v4().to_string()[..8]);
        // Booked order is the reverse of trade order; one order has never traded.
        let old_trade = seed_order_state(&pool, principal_id, instrument_id, &tag).await;
        let new_trade = seed_order_state(&pool, principal_id, instrument_id, &tag).await;
        let untraded = seed_order_state(&pool, principal_id, instrument_id, &tag).await;
        set_times(&pool, old_trade, "2026-11-03T00:00:00Z", Some("2026-11-01T10:00:00Z"), None, "API").await;
        set_times(&pool, new_trade, "2026-11-02T00:00:00Z", Some("2026-11-02T10:00:00Z"), None, "API").await;
        set_times(&pool, untraded, "2026-11-04T00:00:00Z", None, None, "API").await;
        let fill = |id: Uuid, est: bool| {
            let pool = pool.clone();
            async move {
                sqlx::query(
                    "INSERT INTO order_event (order_id, version, event_id, event_type, actor, payload_json, schema_version) \
                     VALUES ($1, 1, gen_random_uuid(), 'order_filled', 't', $2, 0)",
                )
                .bind(id)
                .bind(if est { serde_json::json!({"trade_time_estimated": true}) } else { serde_json::json!({}) })
                .execute(&pool).await.expect("fill event");
            }
        };
        fill(old_trade, true).await;
        fill(new_trade, false).await;

        let state = test_app_state(pool);
        let rows = load_blotter(&state, &no_filter(Some(tag)), BlotterScope::All).await.expect("blotter");
        let ids: Vec<Uuid> = rows.iter().map(|r| r.order_id).collect();
        assert_eq!(ids, vec![new_trade, old_trade, untraded], "trade_time DESC NULLS LAST");
        let (n, o, u) = (&rows[0], &rows[1], &rows[2]);
        assert_eq!(n.trade_time.unwrap().to_rfc3339(), "2026-11-02T10:00:00+00:00");
        assert_eq!(n.booked_at.to_rfc3339(), "2026-11-02T00:00:00+00:00");
        assert_eq!(n.booked_at, n.created_at);
        assert_eq!(n.placed_at, n.booked_at, "no venue time: placed = booked");
        assert!(!n.trade_time_estimated);
        assert!(o.trade_time_estimated);
        assert!(u.trade_time.is_none() && !u.trade_time_estimated);
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn only_the_latest_fill_decides_trade_time_estimated() {
        let pool = test_pool().await;
        let (principal_id, _) = seed_principal(&pool, "blotter-latest-est").await;
        let instrument_id = seed_instrument(&pool, "BLOTEST").await;
        let tag = format!("le-{}", &Uuid::new_v4().to_string()[..8]);
        let early_est = seed_order_state(&pool, principal_id, instrument_id, &tag).await;
        let late_est = seed_order_state(&pool, principal_id, instrument_id, &tag).await;
        // (order, version, occurred_at, estimated)
        for (id, v, at, est) in [
            (early_est, 1_i64, "2026-11-01T10:00:00Z", true),
            (early_est, 2, "2026-11-01T11:00:00Z", false),
            (late_est, 1, "2026-11-01T10:00:00Z", false),
            (late_est, 2, "2026-11-01T11:00:00Z", true),
        ] {
            sqlx::query(
                "INSERT INTO order_event (order_id, version, event_id, event_type, actor, payload_json, \
                 schema_version, occurred_at) \
                 VALUES ($1, $2, gen_random_uuid(), 'order_partially_filled', 't', $3, 0, $4::timestamptz)",
            )
            .bind(id).bind(v)
            .bind(serde_json::json!({ "trade_time_estimated": est }))
            .bind(at)
            .execute(&pool).await.expect("fill event");
        }
        let state = test_app_state(pool);
        let rows = load_blotter(&state, &no_filter(Some(tag)), BlotterScope::All).await.expect("blotter");
        let by = |id| rows.iter().find(|r| r.order_id == id).unwrap();
        assert!(!by(early_est).trade_time_estimated, "latest fill is exact");
        assert!(by(late_est).trade_time_estimated, "latest fill is estimated");
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn order_detail_returns_trade_times() {
        let pool = test_pool().await;
        let (principal_id, _) = seed_principal(&pool, "detail-times").await;
        let instrument_id = seed_instrument(&pool, "DETTIME").await;
        let order = seed_order_state(&pool, principal_id, instrument_id, "detail-times").await;
        set_times(&pool, order, "2026-11-05T00:00:00Z", Some("2026-11-04T10:00:00Z"), None, "EXTERNAL").await;
        sqlx::query(
            "INSERT INTO order_event (order_id, version, event_id, event_type, actor, payload_json, schema_version) \
             VALUES ($1, 1, gen_random_uuid(), 'order_filled', 't', '{\"trade_time_estimated\": true}', 0)",
        )
        .bind(order).execute(&pool).await.expect("fill event");

        let d = load_order_detail(&pool, order).await.expect("detail");
        assert_eq!(d.times.trade_time.unwrap().to_rfc3339(), "2026-11-04T10:00:00+00:00");
        assert_eq!(d.times.booked_at.to_rfc3339(), "2026-11-05T00:00:00+00:00");
        assert_eq!(d.times.placed_at, d.times.booked_at);
        assert!(d.times.placed_is_first_seen && d.times.trade_time_estimated);
        assert!(d.state.observed);
        let json = serde_json::to_value(&d).unwrap();
        for k in ["order_id", "placed_at", "placed_is_first_seen", "trade_time", "booked_at",
                  "trade_time_estimated", "updated_at", "status"] {
            assert!(json.get(k).is_some(), "missing {k}");
        }
    }

    /// An armed algo parent (arrival 100) with `cum` of `qty` filled at `avg`.
    async fn algo_parent(pool: &sqlx::PgPool, principal: Uuid, instrument: i64, tag: &str, side: &str, qty: f64, cum: f64, avg: Option<f64>) -> Uuid {
        let id = seed_order_state(pool, principal, instrument, tag).await;
        sqlx::query(
            "UPDATE order_state SET side = $2, original_qty = $3, cum_qty = $4, leaves_qty = $3 - $4, avg_px = $5, status = 'armed' WHERE order_id = $1",
        )
        .bind(id).bind(side).bind(qty).bind(cum).bind(avg)
        .execute(pool).await.unwrap();
        let mut conn = pool.acquire().await.unwrap();
        crate::algos::store::insert(&mut conn, &crate::algos::store::sample(id)).await.unwrap();
        id
    }

    /// An open child of `parent` with `leaves` left.
    async fn algo_child(pool: &sqlx::PgPool, parent: Uuid, leaves: f64) -> Uuid {
        let child = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO order_state (order_id, client_order_id, principal_id, portfolio_id, account_id, broker_connection_code, \
                instrument_id, side, order_type, time_in_force, limit_price, original_qty, leaves_qty, cum_qty, status, version, origin, \
                parent_order_id, contingency) \
             SELECT $2, client_order_id, principal_id, portfolio_id, account_id, broker_connection_code, instrument_id, side, 'limit', 'gtc', \
                100, $3, $3, 0, 'routed', 0, 'API', order_id, 'algo' FROM order_state WHERE order_id = $1",
        )
        .bind(parent).bind(child).bind(leaves)
        .execute(pool).await.unwrap();
        child
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn algo_view_shows_progress_arrival_and_slippage() {
        let pool = test_pool().await;
        let (principal_id, _) = seed_principal(&pool, "algo-view").await;
        let instrument_id = seed_instrument(&pool, "ALGOVIEW").await;
        let order = algo_parent(&pool, principal_id, instrument_id, "algo-view", "buy", 10.0, 4.0, Some(101.0)).await;
        algo_child(&pool, order, 6.0).await;
        let a = load_order_detail(&pool, order).await.expect("detail").algo.expect("algo block");
        assert_eq!((a.kind.as_str(), a.state.as_str(), a.arrival_px), ("twap", "running", 100.0));
        assert_eq!((a.progress, a.filled_qty, a.working_qty, a.avg_px), (0.4, 4.0, 6.0, Some(101.0)));
        // bought at 101 against 100: a cost of 100 bps
        assert!((a.slippage_bps.unwrap() - 100.0).abs() < 1e-9);
        let json = serde_json::to_value(load_order_detail(&pool, order).await.unwrap()).unwrap();
        assert_eq!(json["algo"]["progress"], 0.4);
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn slippage_sign_for_a_sell() {
        let pool = test_pool().await;
        let (principal_id, _) = seed_principal(&pool, "algo-sell").await;
        let instrument_id = seed_instrument(&pool, "ALGOSELL").await;
        let low = algo_parent(&pool, principal_id, instrument_id, "algo-sell", "sell", 10.0, 4.0, Some(99.0)).await;
        let high = algo_parent(&pool, principal_id, instrument_id, "algo-sell", "sell", 10.0, 4.0, Some(101.0)).await;
        let none = algo_parent(&pool, principal_id, instrument_id, "algo-sell", "sell", 10.0, 0.0, None).await;
        let bps = |id| { let pool = pool.clone(); async move { load_order_detail(&pool, id).await.unwrap().algo.unwrap().slippage_bps } };
        // sold below the arrival price is a cost, above it a gain
        assert!((bps(low).await.unwrap() - 100.0).abs() < 1e-9);
        assert!((bps(high).await.unwrap() + 100.0).abs() < 1e-9);
        // no fill, no slippage
        assert_eq!(bps(none).await, None);
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn order_list_returns_the_algo_block_for_parents_only() {
        let pool = test_pool().await;
        let (principal_id, _) = seed_principal(&pool, "algo-list").await;
        let instrument_id = seed_instrument(&pool, "ALGOLIST").await;
        let tag = format!("al-{}", &Uuid::new_v4().to_string()[..8]);
        let parent = algo_parent(&pool, principal_id, instrument_id, &tag, "buy", 10.0, 0.0, None).await;
        let child = algo_child(&pool, parent, 4.0).await;
        let plain = seed_order_state(&pool, principal_id, instrument_id, &tag).await;
        let state = test_app_state(pool);
        let rows = load_blotter(&state, &no_filter(Some(tag)), BlotterScope::All).await.expect("blotter");
        let by = |id| rows.iter().find(|r| r.order_id == id).unwrap();
        assert!(by(parent).algo.is_some());
        assert!(by(plain).algo.is_none());
        // a child names its parent and has no block of its own
        let c = by(child);
        assert_eq!((c.parent_order_id, c.contingency.as_deref(), c.algo.is_none()), (Some(parent), Some("algo"), true));
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn external_order_without_venue_time_marks_placed_first_seen() {
        let pool = test_pool().await;
        let (principal_id, _) = seed_principal(&pool, "blotter-first-seen").await;
        let instrument_id = seed_instrument(&pool, "BLOTSEEN").await;
        let tag = format!("fs-{}", &Uuid::new_v4().to_string()[..8]);
        let ext_no_venue = seed_order_state(&pool, principal_id, instrument_id, &tag).await;
        let ext_venue = seed_order_state(&pool, principal_id, instrument_id, &tag).await;
        let own = seed_order_state(&pool, principal_id, instrument_id, &tag).await;
        set_times(&pool, ext_no_venue, "2026-11-05T00:00:00Z", None, None, "EXTERNAL").await;
        set_times(&pool, ext_venue, "2026-11-06T00:00:00Z", None, Some("2026-11-01T09:00:00Z"), "EXTERNAL").await;
        set_times(&pool, own, "2026-11-07T00:00:00Z", None, None, "API").await;

        let state = test_app_state(pool);
        let rows = load_blotter(&state, &no_filter(Some(tag)), BlotterScope::All).await.expect("blotter");
        let by = |id| rows.iter().find(|r| r.order_id == id).unwrap();
        let a = by(ext_no_venue);
        assert!(a.placed_is_first_seen);
        assert_eq!(a.placed_at, a.booked_at);
        let b = by(ext_venue);
        assert!(!b.placed_is_first_seen);
        assert_eq!(b.placed_at.to_rfc3339(), "2026-11-01T09:00:00+00:00");
        assert!(!by(own).placed_is_first_seen);
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn positions_include_instrument_name() {
        let pool = test_pool().await;
        let (principal_id, _) = seed_principal(&pool, "pos-name").await;
        let instrument_id = seed_instrument(&pool, "POSNAME").await;
        let order = seed_order_state(&pool, principal_id, instrument_id, "pos-name").await;
        let portfolio_id: Uuid = sqlx::query_scalar("SELECT portfolio_id FROM order_state WHERE order_id = $1")
            .bind(order).fetch_one(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO position (portfolio_id, instrument_id, net_qty, avg_cost, realized_pnl) \
             VALUES ($1, $2, 1, 10, 0), ($1, '999999999', 1, 10, 0)",
        )
        .bind(portfolio_id).bind(instrument_id.to_string())
        .execute(&pool).await.unwrap();

        let state = test_app_state(pool);
        let rows = load_positions(&state, portfolio_id).await.expect("positions").positions;
        let known = rows.iter().find(|p| p.instrument_id == instrument_id.to_string()).unwrap();
        assert_eq!(known.instrument_name.as_deref(), Some("Watchlist test instrument"));
        assert!(known.instrument_symbol.as_deref().unwrap().starts_with("WATCHPOSNAME"));
        let orphan = rows.iter().find(|p| p.instrument_id == "999999999").unwrap();
        assert!(orphan.instrument_name.is_none() && orphan.instrument_symbol.is_none());
    }

    /// Mirrors the existing actor-attribution test's `AppState::new(...)` call
    /// exactly (src/handlers.rs, the test just above this one) — empty registry,
    /// a throwaway quote channel. Nothing in these tests routes an
    /// order or reads the registry, so an empty one is correct, not a stub.
    pub(crate) fn test_app_state(pool: sqlx::PgPool) -> AppState {
        use gateway::adapter::BrokerRegistry;
        use gateway::stream_health::StreamHealthRegistry;

        AppState::new(
            pool,
            BrokerRegistry::new(),
            StreamHealthRegistry::new(),
            crate::event_bus::EventBus::new(),
            gateway::contract::EngineHandle::new().0,
            std::sync::Arc::new(gateway::md::MarketDataGateway::new(StreamHealthRegistry::new()).0),
            crate::sessions::SessionConfig {
                cookie_policy: crate::sessions::cookie_policy("localhost:3001", None),
                ttl: crate::sessions::SessionTtl::default(),
                public_base_url: None,
            },
        )
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn venues_lists_the_granted_venue_and_hides_the_rest() {
        let pool = test_pool().await;
        let (principal_id, principal_code) = seed_principal(&pool, "venues-test").await;
        let instrument_id = seed_instrument(&pool, "VENUETEST").await;

        // Broker A: active connection granted to this portfolio -> listed, eligible.
        let broker_a = format!("VENUEA{}", Uuid::new_v4().simple());
        let conn_a = format!("venue-test-conn-a-{}", Uuid::new_v4());
        sqlx::query(
            "INSERT INTO broker_connection (code, broker_code, environment, status) VALUES ($1, $2, 'PAPER', 'ACTIVE')",
        )
        .bind(&conn_a)
        .bind(&broker_a)
        .execute(&pool)
        .await
        .expect("seed broker_connection a");
        sqlx::query(
            "INSERT INTO broker_instrument (instrument_id, broker_code, broker_symbol, is_tradeable) VALUES ($1, $2, 'VENUETEST', true)",
        )
        .bind(instrument_id)
        .bind(&broker_a)
        .execute(&pool)
        .await
        .expect("seed broker_instrument a");

        let portfolio_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO portfolio (id, code, name, status) VALUES ($1, $2, 'Venues test portfolio', 'ACTIVE')",
        )
        .bind(portfolio_id)
        .bind(format!("venues-test-portfolio-{portfolio_id}"))
        .execute(&pool)
        .await
        .expect("seed portfolio");
        crate::order_entry::tests::grant_venues(&pool, portfolio_id, &[&conn_a]).await;
        sqlx::query(
            "INSERT INTO principal_portfolio_grant (id, principal_id, portfolio_id, can_view) VALUES ($1, $2, $3, true)",
        )
        .bind(Uuid::new_v4())
        .bind(principal_id)
        .bind(portfolio_id)
        .execute(&pool)
        .await
        .expect("seed grant");

        // Broker B: also cataloged, but not granted -> not listed.
        let broker_b = format!("VENUEB{}", Uuid::new_v4().simple());
        let conn_b = format!("venue-test-conn-b-{}", Uuid::new_v4());
        sqlx::query(
            "INSERT INTO broker_connection (code, broker_code, environment, status) VALUES ($1, $2, 'PAPER', 'ACTIVE')",
        )
        .bind(&conn_b)
        .bind(&broker_b)
        .execute(&pool)
        .await
        .expect("seed broker_connection b");
        sqlx::query(
            "INSERT INTO broker_instrument (instrument_id, broker_code, broker_symbol, is_tradeable) VALUES ($1, $2, 'VENUETEST', true)",
        )
        .bind(instrument_id)
        .bind(&broker_b)
        .execute(&pool)
        .await
        .expect("seed broker_instrument b");

        let state = test_app_state(pool);
        let auth = AuthContext::machine(principal_id, principal_code);

        let result = get_portfolio_venues(
            State(state),
            Extension(auth),
            Path(portfolio_id),
            Query(VenuesQuery { instrument_id: instrument_id.to_string() }),
        )
        .await
        .expect("should succeed")
        .0;

        assert_eq!(result.len(), 1);
        let a = &result[0];
        assert_eq!(a.broker_code, broker_a);
        assert!(a.eligible);
        assert_eq!(a.reason, None);
    }

    /// `broker_connection` is UNIQUE(broker_code, environment), not UNIQUE(broker_code)
    /// — the same broker can have a PAPER and a LIVE connection side by side, and a
    /// single broker_instrument row (one per instrument+broker) must fan out to both.
    /// Guards against a future join "simplification" (DISTINCT ON broker_code, a
    /// scalar subquery, …) silently collapsing the two environments into one.
    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn venues_fans_out_across_environments_of_the_same_broker() {
        let pool = test_pool().await;
        let (principal_id, principal_code) = seed_principal(&pool, "venues-envs").await;
        let instrument_id = seed_instrument(&pool, "VENUEENV").await;

        let broker = format!("VENUEENV{}", Uuid::new_v4().simple());
        let conn_paper = format!("venue-env-conn-paper-{}", Uuid::new_v4());
        let conn_live = format!("venue-env-conn-live-{}", Uuid::new_v4());
        sqlx::query(
            "INSERT INTO broker_connection (code, broker_code, environment, status) VALUES ($1, $2, 'PAPER', 'ACTIVE')",
        )
        .bind(&conn_paper)
        .bind(&broker)
        .execute(&pool)
        .await
        .expect("seed broker_connection paper");
        sqlx::query(
            "INSERT INTO broker_connection (code, broker_code, environment, status) VALUES ($1, $2, 'LIVE', 'ACTIVE')",
        )
        .bind(&conn_live)
        .bind(&broker)
        .execute(&pool)
        .await
        .expect("seed broker_connection live");
        sqlx::query(
            "INSERT INTO broker_instrument (instrument_id, broker_code, broker_symbol, is_tradeable) VALUES ($1, $2, 'VENUEENV', true)",
        )
        .bind(instrument_id)
        .bind(&broker)
        .execute(&pool)
        .await
        .expect("seed broker_instrument");

        let portfolio_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO portfolio (id, code, name, status) VALUES ($1, $2, 'Venues envs test portfolio', 'ACTIVE')",
        )
        .bind(portfolio_id)
        .bind(format!("venues-envs-portfolio-{portfolio_id}"))
        .execute(&pool)
        .await
        .expect("seed portfolio");
        crate::order_entry::tests::grant_venues(&pool, portfolio_id, &[&conn_paper, &conn_live]).await;
        sqlx::query(
            "INSERT INTO principal_portfolio_grant (id, principal_id, portfolio_id, can_view) VALUES ($1, $2, $3, true)",
        )
        .bind(Uuid::new_v4())
        .bind(principal_id)
        .bind(portfolio_id)
        .execute(&pool)
        .await
        .expect("seed grant");

        let state = test_app_state(pool);
        let auth = AuthContext::machine(principal_id, principal_code);

        let result = get_portfolio_venues(
            State(state),
            Extension(auth),
            Path(portfolio_id),
            Query(VenuesQuery { instrument_id: instrument_id.to_string() }),
        )
        .await
        .expect("should succeed")
        .0;

        assert_eq!(result.len(), 2, "one row per environment, not one per broker_code");
        assert!(result.iter().all(|v| v.broker_code == broker));
        let paper = result.iter().find(|v| v.environment.as_deref() == Some("PAPER")).expect("paper row present");
        assert_eq!(paper.broker_connection_code.as_deref(), Some(conn_paper.as_str()));
        let live = result.iter().find(|v| v.environment.as_deref() == Some("LIVE")).expect("live row present");
        assert_eq!(live.broker_connection_code.as_deref(), Some(conn_live.as_str()));
    }

    #[tokio::test]
    #[ignore = "needs a live Postgres; run with --ignored"]
    async fn venues_for_an_uncataloged_instrument_is_an_empty_list_not_an_error() {
        let pool = test_pool().await;
        let (principal_id, principal_code) = seed_principal(&pool, "venues-empty").await;
        let portfolio_id = Uuid::new_v4();
        sqlx::query("INSERT INTO portfolio (id, code, name, status) VALUES ($1, $2, 'Empty test portfolio', 'ACTIVE')")
            .bind(portfolio_id)
            .bind(format!("venues-empty-portfolio-{portfolio_id}"))
            .execute(&pool)
            .await
            .expect("seed portfolio");
        sqlx::query(
            "INSERT INTO principal_portfolio_grant (id, principal_id, portfolio_id, can_view) VALUES ($1, $2, $3, true)",
        )
        .bind(Uuid::new_v4())
        .bind(principal_id)
        .bind(portfolio_id)
        .execute(&pool)
        .await
        .expect("seed grant");

        let state = test_app_state(pool);
        let auth = AuthContext::machine(principal_id, principal_code);
        let result = get_portfolio_venues(
            State(state),
            Extension(auth),
            Path(portfolio_id),
            Query(VenuesQuery { instrument_id: "999999999".to_string() }),
        )
        .await
        .expect("should succeed")
        .0;

        assert!(result.is_empty());
    }

    /// A synthetic stop that the trigger refused shows its cancel reason and
    /// `synthetic = true` in the blotter. Needs OMS_RELOAD_TEST_DATABASE_URL.
    #[tokio::test]
    #[ignore = "requires disposable Postgres via OMS_RELOAD_TEST_DATABASE_URL"]
    async fn a_canceled_synthetic_stop_shows_its_reason_in_the_blotter() {
        use crate::order_entry::tests::{stop_request, synthetic_world};
        use crate::order_entry::{submit, trigger_stop, Origin, TriggerOutcome};

        let (state, me, pf, inst, _venue) = synthetic_world("BLOTSTOP").await;
        let mut req = stop_request(pf, inst, serde_json::json!({}));
        req.client_order_id = "blot-stop".to_string();
        let id = Uuid::parse_str(&req.order_id).unwrap();
        submit(&state, &me, req, Origin::Api).await.unwrap();
        crate::risk_kill::tighten(&state, pf, risk::TradingState::Halted, "pm").await.unwrap();
        let TriggerOutcome::Canceled { reason } = trigger_stop(&state, id, 90.0).await.unwrap() else {
            panic!("the halted portfolio must refuse the trigger");
        };

        let rows = load_blotter(&state, &no_filter(Some("blot-stop".to_string())), BlotterScope::All)
            .await
            .expect("blotter");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, "canceled");
        assert!(rows[0].synthetic, "the row keeps its synthetic flag");
        assert_eq!(rows[0].cancel_reason.as_deref(), Some(reason.as_str()));
        assert!(reason.starts_with("stop not sent:"), "{reason}");
    }
}




 
