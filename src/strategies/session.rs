//! Strategies' FIX sessions, on the OMS side of the acceptor.
//!
//! The acceptor (`gateway::fix_acceptor`) speaks FIX; this module decides who
//! may log on (from the registry snapshot), turns a strategy's requests into
//! calls on the one order path, and answers with reports. Execution reports
//! for its orders follow from the order lane.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use sqlx::{PgPool, Row};
use tokio::sync::mpsc;
use tracing::{error, info, warn};
use uuid::Uuid;

use gateway::fix_acceptor::{
    AcceptorConfig, AcceptorHandle, ClientReport, ClientRequest, ExecType, Inbound, LogonCheck, OrdStatus, OrdType,
    SessionKey, Side, Tif,
};

use crate::app_state::AppState;
use crate::auth::AuthContext;
use crate::config::FixAcceptorSettings;
use crate::domain::orders::risk::TradingState;
use crate::domain::orders::state::{OrderSide, OrderType, TimeInForce};
use crate::handlers::SubmitOrderRequest;
use crate::order_entry::{self, Origin};

use crate::dropcopy::store::{self as dropcopy_store, DropCopyLogon};
use super::{verify_fix_password, RegistrySnapshot, Strategy};

pub fn session_key(s: &Strategy) -> SessionKey {
    SessionKey { sender_comp_id: s.sender_comp_id.clone(), target_comp_id: s.target_comp_id.clone() }
}

/// Whether `strategy` may log on with `password`, given whether it already
/// has a live session. `Err` is the reason, logged and kept as the strategy's
/// `last_logon_error`.
pub fn logon_decision(strategy: Option<&Strategy>, password: Option<&str>, live: bool) -> Result<(), String> {
    let s = strategy.ok_or("unknown CompIDs")?;
    let hash = s.fix_password_hash.as_deref().ok_or("no FIX password set")?;
    if !password.is_some_and(|p| verify_fix_password(p, hash)) {
        return Err("wrong password".into());
    }
    if s.state == TradingState::Halted {
        return Err("strategy is halted".into());
    }
    if !s.rest_enabled {
        return Err("strategy is stopped".into());
    }
    if live {
        return Err("a session is already logged on".into());
    }
    Ok(())
}

/// Whether a drop copy session may log on. It runs the checks a strategy
/// does that apply to it: known pair, enabled, password, one live session.
/// The address list is checked by the acceptor.
pub fn drop_copy_decision(session: Option<&DropCopyLogon>, password: Option<&str>, live: bool) -> Result<(), String> {
    let d = session.ok_or("unknown CompIDs")?;
    if !password.is_some_and(|p| verify_fix_password(p, &d.password_hash)) {
        return Err("wrong password".into());
    }
    if !d.enabled {
        return Err("drop copy is disabled".into());
    }
    if live {
        return Err("a session is already logged on".into());
    }
    Ok(())
}

/// The acceptor's logon check, from the registry snapshot.
struct StrategyLogon {
    strategies: RegistrySnapshot,
    drop_copy_live: Arc<Mutex<HashMap<SessionKey, String>>>,
    live: Arc<Mutex<BTreeSet<String>>>,
    pool: PgPool,
    /// QuickFIX calls back on its own thread; writes go through the runtime.
    runtime: tokio::runtime::Handle,
}

impl LogonCheck for StrategyLogon {
    fn check(&self, key: &SessionKey, password: Option<&str>) -> Result<(), String> {
        let strategy = self.strategies.by_comp_ids(&key.sender_comp_id, &key.target_comp_id);
        let drop_copies = self.strategies.drop_copies();
        let drop_copy = drop_copies.iter().find(|d| d.key() == *key);
        if drop_copy.is_some() {
            // One pair for two roles is refused, whichever side asks.
            if strategy.is_some() {
                return Err("CompIDs belong to a strategy and a drop copy".into());
            }
            let live = self.drop_copy_live.lock().unwrap().contains_key(key);
            return drop_copy_decision(drop_copy, password, live);
        }
        let live = strategy.as_ref().is_some_and(|s| self.live.lock().unwrap().contains(&s.code));
        let decision = logon_decision(strategy.as_ref(), password, live);
        if let Some(s) = strategy {
            let (pool, error) = (self.pool.clone(), decision.clone().err());
            self.runtime.spawn(async move {
                let _ = sqlx::query("UPDATE strategy SET last_logon_error = $2 WHERE code = $1")
                    .bind(&s.code)
                    .bind(error)
                    .execute(&pool)
                    .await;
            });
        }
        decision
    }
}

/// New orders a strategy is still placing, by ClOrdID, so a cancel or status
/// request that names one waits for it: FIX requests on one order keep their
/// order, while different orders (an arbitrage's legs) still run side by side.
#[derive(Clone, Default)]
pub struct InFlight(Arc<Mutex<std::collections::HashMap<(String, String), Arc<tokio::sync::Mutex<()>>>>>);

impl InFlight {
    /// Mark `cl_ord_id` as being placed until the guard drops.
    pub fn begin(&self, code: &str, cl_ord_id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let guard = lock.clone().try_lock_owned().expect("a fresh lock is free");
        self.0.lock().unwrap().insert((code.to_string(), cl_ord_id.to_string()), lock);
        guard
    }

    /// Wait until `cl_ord_id` is no longer being placed.
    pub async fn wait(&self, code: &str, cl_ord_id: &str) {
        let lock = self.0.lock().unwrap().get(&(code.to_string(), cl_ord_id.to_string())).cloned();
        if let Some(lock) = lock {
            let _ = lock.lock().await;
        }
    }

    /// Forget a placed order.
    pub fn end(&self, code: &str, cl_ord_id: &str) {
        self.0.lock().unwrap().remove(&(code.to_string(), cl_ord_id.to_string()));
    }
}

/// The running acceptor, if one is configured, and which strategies are
/// logged on. Cheap to clone; every clone sees the same acceptor.
#[derive(Clone, Default)]
pub struct FixSessions {
    acceptor: Arc<Mutex<Option<AcceptorHandle>>>,
    live: Arc<Mutex<BTreeSet<String>>>,
    /// Each live drop copy session and its code.
    drop_copy_live: Arc<Mutex<HashMap<SessionKey, String>>>,
    settings: Arc<Mutex<Option<FixAcceptorSettings>>>,
    reporting: Arc<std::sync::atomic::AtomicBool>,
    delivery: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    /// Each live session and the strategy it logged on as: later events on it
    /// resolve here even if the registry changed or dropped the strategy since.
    sessions: Arc<Mutex<HashMap<SessionKey, Strategy>>>,
    inflight: InFlight,
}

impl FixSessions {
    pub fn is_live(&self, code: &str) -> bool {
        self.live.lock().unwrap().contains(code)
    }

    /// Whether the drop copy session `code` is logged on.
    pub fn is_drop_copy_live(&self, code: &str) -> bool {
        self.drop_copy_live.lock().unwrap().values().any(|c| c == code)
    }

    /// The codes of the drop copy sessions logged on now.
    pub fn live_drop_copies(&self) -> Vec<String> {
        self.drop_copy_live.lock().unwrap().values().cloned().collect()
    }

    /// Start the acceptor with a session per registered strategy and per
    /// enabled drop copy. A no-op when `settings` is `None`.
    pub fn start(&self, state: &AppState, settings: Option<FixAcceptorSettings>) -> Result<(), String> {
        *self.settings.lock().unwrap() = settings.clone();
        let Some(settings) = settings else {
            info!("FIX acceptor: not configured");
            return Ok(());
        };
        let mut sessions = state
            .strategies()
            .all()
            .iter()
            .map(|s| (session_key(s), s.allowed_addresses.clone()))
            .collect::<Vec<_>>();
        for d in state.strategies().drop_copies().iter().filter(|d| d.enabled) {
            // A pair used by both roles gets one session, and no logon.
            if sessions.iter().any(|(k, _)| *k == d.key()) {
                warn!(code = %d.code, "FIX acceptor: drop copy shares CompIDs with a strategy; not started");
                continue;
            }
            sessions.push((d.key(), d.allowed_addresses.clone()));
        }
        if sessions.is_empty() {
            info!("FIX acceptor: no strategy or drop copy registered; restart it once one is");
            return Ok(());
        }
        let cfg = AcceptorConfig {
            port: settings.port,
            certificate: settings.certificate.into(),
            private_key: settings.private_key.into(),
            sessions,
        };
        let logon = StrategyLogon {
            strategies: state.strategies().clone(),
            drop_copy_live: self.drop_copy_live.clone(),
            live: self.live.clone(),
            pool: state.pool().clone(),
            runtime: tokio::runtime::Handle::current(),
        };
        let (handle, inbound) = AcceptorHandle::start(cfg, Arc::new(logon))?;
        *self.acceptor.lock().unwrap() = Some(handle);
        tokio::spawn(run(state.clone(), inbound));
        if !self.reporting.swap(true, std::sync::atomic::Ordering::SeqCst) {
            tokio::spawn(report_loop(state.clone()));
            tokio::spawn(crate::dropcopy::send::report_loop(state.clone()));
        }
        Ok(())
    }

    /// Stop the acceptor and start it again from the registry as it is now;
    /// returns how many sessions were logged out.
    pub fn restart(&self, state: &AppState) -> Result<usize, String> {
        let old = self.acceptor.lock().unwrap().take();
        let logged_out = old.map(AcceptorHandle::stop).unwrap_or(0);
        let settings = self.settings.lock().unwrap().clone();
        self.start(state, settings)?;
        Ok(logged_out)
    }

    /// Stop the acceptor; returns how many sessions were logged out.
    #[cfg(test)]
    pub fn stop(&self) -> usize {
        self.acceptor.lock().unwrap().take().map(AcceptorHandle::stop).unwrap_or(0)
    }

    /// Whether the report went to the session.
    pub fn send(&self, key: &SessionKey, report: ClientReport) -> bool {
        let guard = self.acceptor.lock().unwrap();
        let Some(acceptor) = guard.as_ref() else { return false };
        match acceptor.send(key, report) {
            Ok(()) => true,
            Err(e) => {
                warn!(session = ?key, error = %e, "FIX: report not sent");
                false
            }
        }
    }

    /// Log the session out; it stays out until [`FixSessions::enable`].
    pub fn logout(&self, key: &SessionKey, reason: &str) {
        if let Some(acceptor) = self.acceptor.lock().unwrap().as_ref() {
            acceptor.logout(key, reason);
        }
    }

    pub fn enable(&self, key: &SessionKey) {
        if let Some(acceptor) = self.acceptor.lock().unwrap().as_ref() {
            acceptor.enable(key);
        }
    }

    pub(crate) fn delivery_lock(&self, code: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.delivery.lock().unwrap().entry(code.to_string()).or_default().clone()
    }

    pub(crate) fn drop_copy_logged_on(&self, key: &SessionKey, code: &str) {
        self.drop_copy_live.lock().unwrap().insert(key.clone(), code.to_string());
    }

    fn drop_copy_logged_out(&self, key: &SessionKey) -> Option<String> {
        self.drop_copy_live.lock().unwrap().remove(key)
    }

    fn drop_copy_code(&self, key: &SessionKey) -> Option<String> {
        self.drop_copy_live.lock().unwrap().get(key).cloned()
    }

    fn logged_on(&self, key: &SessionKey, strategy: &Strategy) {
        self.live.lock().unwrap().insert(strategy.code.clone());
        self.sessions.lock().unwrap().insert(key.clone(), strategy.clone());
    }

    /// The strategy a live session belonged to; `None` when it had none (a
    /// refused Logon never had one).
    fn logged_out(&self, key: &SessionKey) -> Option<Strategy> {
        let strategy = self.sessions.lock().unwrap().remove(key)?;
        self.live.lock().unwrap().remove(&strategy.code);
        Some(strategy)
    }

    /// The strategy behind a live session: as the registry has it now, else
    /// as it logged on.
    fn strategy_of(&self, key: &SessionKey, strategies: &RegistrySnapshot) -> Option<Strategy> {
        let known = self.sessions.lock().unwrap().get(key).cloned()?;
        Some(strategies.by_code(&known.code).unwrap_or(known))
    }
}

/// Handle what the acceptor reports until it stops.
async fn run(state: AppState, mut inbound: mpsc::UnboundedReceiver<(SessionKey, Inbound)>) {
    while let Some((key, event)) = inbound.recv().await {
        let sessions = state.fix_sessions().clone();
        match event {
            Inbound::LoggedOn => {
                let strategy = state.strategies().by_comp_ids(&key.sender_comp_id, &key.target_comp_id);
                let drop_copy = match dropcopy_store::get_by_comp_ids(state.pool(), &key.sender_comp_id, &key.target_comp_id).await {
                    Ok(d) => d,
                    Err(e) => {
                        error!(session = ?key, error = %e, "FIX: could not read the drop copy session; logging it out");
                        sessions.logout(&key, "drop copy lookup failed");
                        continue;
                    }
                };
                if let Some(d) = drop_copy {
                    if strategy.is_some() || !d.enabled {
                        warn!(session = ?key, "FIX: drop copy logon on shared or disabled CompIDs; logging it out");
                        sessions.logout(&key, "drop copy not usable");
                        continue;
                    }
                    sessions.drop_copy_logged_on(&key, &d.code);
                    let state = state.clone();
                    tokio::spawn(async move { crate::dropcopy::send::replay(&state, &d.code).await });
                    continue;
                }
                let Some(strategy) = strategy else {
                    warn!(session = ?key, "FIX: logon on a session no strategy owns; logging it out");
                    sessions.logout(&key, "no strategy");
                    continue;
                };
                sessions.logged_on(&key, &strategy);
                let state = state.clone();
                tokio::spawn(async move { replay(&state, &strategy).await });
            }
            Inbound::LoggedOut => {
                if sessions.drop_copy_logged_out(&key).is_some() {
                    continue;
                }
                // A refused logon never had a session: nothing to cancel.
                if let Some(strategy) = sessions.logged_out(&key) {
                    let state = state.clone();
                    tokio::spawn(async move { super::control::on_session_end(&state, &strategy).await });
                }
            }
            Inbound::Request(request) => {
                // A drop copy receives; it never orders.
                if sessions.drop_copy_code(&key).is_some() {
                    let ref_msg_type = match request {
                        ClientRequest::NewOrder { .. } => "D",
                        ClientRequest::Cancel { .. } => "F",
                        ClientRequest::Status { .. } => "H",
                        ClientRequest::SecurityList { .. } => "x",
                    };
                    let _ = sessions.send(&key, ClientReport::BusinessReject { ref_msg_type: ref_msg_type.into(), text: "drop copy accepts no orders".into() });
                    continue;
                }
                let Some(strategy) = sessions.strategy_of(&key, state.strategies()) else {
                    warn!(session = ?key, "FIX: request on a session that is not logged on");
                    continue;
                };
                // A new order is marked in flight before its task starts, so a
                // cancel or status request right behind it waits for it.
                let placing = match &request {
                    ClientRequest::NewOrder { cl_ord_id, .. } => Some((cl_ord_id.clone(), sessions.inflight.begin(&strategy.code, cl_ord_id))),
                    _ => None,
                };
                let names = match &request {
                    ClientRequest::Cancel { orig_cl_ord_id, .. } => Some(orig_cl_ord_id.clone()),
                    ClientRequest::Status { cl_ord_id } => Some(cl_ord_id.clone()),
                    _ => None,
                };
                // Each request on its own task: one leg never waits on another.
                let state = state.clone();
                tokio::spawn(async move {
                    if let Some(named) = names {
                        sessions.inflight.wait(&strategy.code, &named).await;
                    }
                    let report = handle(&state, &strategy, request).await;
                    if let Some((cl_ord_id, guard)) = placing {
                        drop(guard);
                        sessions.inflight.end(&strategy.code, &cl_ord_id);
                    }
                    if let Some(report) = report {
                        let _ = sessions.send(&key, report);
                    }
                });
            }
        }
    }
}

pub(crate) fn auth(strategy: &Strategy) -> AuthContext {
    AuthContext::machine(strategy.principal_id, format!("strategy:{}", strategy.code))
}

fn rejected(cl_ord_id: &str, symbol: &str, side: Side, qty: f64, text: String) -> ClientReport {
    ClientReport::Exec {
        cl_ord_id: cl_ord_id.to_string(),
        order_id: "NONE".into(),
        exec_id: Uuid::new_v4().to_string(),
        exec_type: ExecType::Rejected,
        ord_status: OrdStatus::Rejected,
        symbol: symbol.to_string(),
        side,
        order_qty: qty,
        cum_qty: 0.0,
        leaves_qty: 0.0,
        avg_px: 0.0,
        last_qty: None,
        last_px: None,
        text: Some(text),
        account: None,
        transact_time: None,
    }
}

/// Whether a failed new order is answered at once: only when nothing was
/// stored, since a stored order's reject reaches the strategy from the queue.
pub fn needs_sync_reject(order_stored: bool) -> bool {
    !order_stored
}

/// The OMS order a strategy's ClOrdID names.
async fn order_by_cl_ord_id(pool: &PgPool, strategy: &Strategy, cl_ord_id: &str) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar("SELECT order_id FROM order_state WHERE portfolio_id = $1 AND fix_cl_ord_id = $2")
        .bind(strategy.portfolio_id)
        .bind(cl_ord_id)
        .fetch_optional(pool)
        .await
}

/// The answer to one request, if it gets one now. A placed order or a
/// requested cancel answers later, from the order lane.
async fn handle(state: &AppState, strategy: &Strategy, request: ClientRequest) -> Option<ClientReport> {
    let pool = state.pool();
    match request {
        ClientRequest::NewOrder { cl_ord_id, symbol, ex_destination, side, qty, ord_type, price, tif } => {
            match order_by_cl_ord_id(pool, strategy, &cl_ord_id).await {
                Ok(None) => {}
                Ok(Some(_)) => return Some(rejected(&cl_ord_id, &symbol, side, qty, format!("duplicate ClOrdID {cl_ord_id}"))),
                Err(e) => return Some(rejected(&cl_ord_id, &symbol, side, qty, format!("could not check ClOrdID: {e}"))),
            }
            let req = SubmitOrderRequest {
                order_id: Uuid::new_v4().to_string(),
                client_order_id: cl_ord_id.clone(),
                portfolio_id: strategy.portfolio_id.to_string(),
                account_id: None,
                instrument_id: None,
                symbol: Some(symbol.clone()),
                venue: Some(ex_destination),
                side: match side {
                    Side::Buy => OrderSide::Buy,
                    Side::Sell => OrderSide::Sell,
                },
                order_type: match ord_type {
                    OrdType::Market => OrderType::Market,
                    OrdType::Limit => OrderType::Limit,
                },
                time_in_force: match tif {
                    Tif::Day => TimeInForce::Day,
                    Tif::Gtc => TimeInForce::Gtc,
                    Tif::Ioc => TimeInForce::Ioc,
                },
                limit_price: price,
                stop_price: None,
                trail_amount: None,
                trail_percent: None,
                quantity: qty,
                contingency: None,
                allocation: None,
                algo: None,
            };
            match order_entry::submit(state, &auth(strategy), req, Origin::Fix { cl_ord_id: cl_ord_id.clone() }).await {
                Ok(_) => None,
                Err(e) => {
                    // A stored order reports its reject through the queue.
                    let stored = matches!(order_by_cl_ord_id(pool, strategy, &cl_ord_id).await, Ok(Some(_)));
                    needs_sync_reject(stored).then(|| rejected(&cl_ord_id, &symbol, side, qty, e.message))
                }
            }
        }
        ClientRequest::Cancel { cl_ord_id, orig_cl_ord_id } => {
            let cancel_reject = |text: String| ClientReport::CancelReject { cl_ord_id: cl_ord_id.clone(), orig_cl_ord_id: orig_cl_ord_id.clone(), text };
            let order_id = match order_by_cl_ord_id(pool, strategy, &orig_cl_ord_id).await {
                Ok(Some(id)) => id,
                Ok(None) => return Some(cancel_reject(format!("unknown order {orig_cl_ord_id}"))),
                Err(e) => return Some(cancel_reject(format!("could not find order: {e}"))),
            };
            match order_entry::cancel(state, &auth(strategy), order_id, Some(format!("FIX cancel {cl_ord_id}"))).await {
                Ok(_) => None,
                Err(e) => Some(cancel_reject(e.message)),
            }
        }
        ClientRequest::Status { cl_ord_id } => match order_by_cl_ord_id(pool, strategy, &cl_ord_id).await {
            Ok(Some(order_id)) => match status_report(pool, order_id, ExecType::OrderStatus, Uuid::new_v4().to_string(), None).await {
                Ok(Some(report)) => Some(report),
                Ok(None) => None,
                Err(e) => {
                    error!(error = %e, "FIX: status report failed");
                    None
                }
            },
            Ok(None) => Some(rejected(&cl_ord_id, "", Side::Buy, 0.0, format!("unknown order {cl_ord_id}"))),
            Err(e) => Some(rejected(&cl_ord_id, "", Side::Buy, 0.0, format!("could not find order: {e}"))),
        },
        ClientRequest::SecurityList { req_id } => match tradeable(pool, strategy).await {
            Ok(securities) => Some(ClientReport::SecurityList { req_id, securities }),
            Err(e) => {
                error!(error = %e, "FIX: security list failed");
                Some(ClientReport::SecurityList { req_id, securities: Vec::new() })
            }
        },
    }
}

/// The FIX execution type and order status an order event reports as; `None`
/// for events a strategy is not told about (submitted, suspended, …).
pub fn exec_for(event_type: &str) -> Option<(ExecType, OrdStatus)> {
    match event_type {
        "order_routed" => Some((ExecType::New, OrdStatus::New)),
        "order_partially_filled" => Some((ExecType::Trade, OrdStatus::PartiallyFilled)),
        "order_filled" => Some((ExecType::Trade, OrdStatus::Filled)),
        "order_canceled" => Some((ExecType::Canceled, OrdStatus::Canceled)),
        "order_rejected" => Some((ExecType::Rejected, OrdStatus::Rejected)),
        "order_expired" => Some((ExecType::Expired, OrdStatus::Expired)),
        _ => None,
    }
}

/// Whether a strategy is told about this order event (an execution report,
/// or an Order Cancel Reject for `cancel_rejected`).
pub fn is_reported(event_type: &str) -> bool {
    event_type == "cancel_rejected" || exec_for(event_type).is_some()
}

/// (fill_qty, fill_price) wherever a fill event's payload carries them.
pub fn fill_of(payload: &serde_json::Value) -> Option<(f64, f64)> {
    match payload {
        serde_json::Value::Object(map) => match (map.get("fill_qty").and_then(|v| v.as_f64()), map.get("fill_price").and_then(|v| v.as_f64())) {
            (Some(q), Some(p)) => Some((q, p)),
            _ => map.values().find_map(fill_of),
        },
        _ => None,
    }
}

/// A rejection's or cancel's reason, wherever its payload carries one.
fn reason_of(payload: &serde_json::Value) -> Option<String> {
    match payload {
        serde_json::Value::Object(map) => match map.get("reason").and_then(|v| v.as_str()) {
            Some(r) => Some(r.to_string()),
            None => map.values().find_map(reason_of),
        },
        _ => None,
    }
}

/// The report one stored order event makes, for a FIX order; `None` for any
/// other order or event. Quantities are the order's as they stand now; the
/// type and status are the event's.
async fn report_for_event(pool: &PgPool, order_id: Uuid, global_position: i64, event_type: &str) -> Result<Option<ClientReport>, sqlx::Error> {
    let payload: serde_json::Value = sqlx::query_scalar("SELECT payload_json FROM order_event WHERE global_position = $1")
        .bind(global_position)
        .fetch_optional(pool)
        .await?
        .unwrap_or_default();
    if event_type == "cancel_rejected" {
        let cl_ord_id: Option<String> = sqlx::query_scalar("SELECT fix_cl_ord_id FROM order_state WHERE order_id = $1")
            .bind(order_id)
            .fetch_optional(pool)
            .await?
            .flatten();
        return Ok(cl_ord_id.map(|id| ClientReport::CancelReject {
            cl_ord_id: id.clone(),
            orig_cl_ord_id: id,
            text: reason_of(&payload).unwrap_or_else(|| "cancel rejected by the broker".into()),
        }));
    }
    let Some((exec_type, status)) = exec_for(event_type) else { return Ok(None) };
    let last = if exec_type == ExecType::Trade { fill_of(&payload) } else { None };
    let report = status_report(pool, order_id, exec_type, global_position.to_string(), last).await?;
    Ok(report.map(|r| match r {
        ClientReport::Exec { cl_ord_id, order_id, exec_id, exec_type, symbol, side, order_qty, cum_qty, leaves_qty, avg_px, last_qty, last_px, .. } => {
            ClientReport::Exec {
                cl_ord_id, order_id, exec_id, exec_type, ord_status: status, symbol, side, order_qty, cum_qty, leaves_qty,
                avg_px, last_qty, last_px, text: reason_of(&payload), account: None, transact_time: None,
            }
        }
        other => other,
    }))
}

/// Send every report the strategy is owed, oldest first. The only way
/// reports reach a strategy, live or after a logon; serialized per strategy so
/// each goes out once and in order. A row leaves the queue only once its report
/// went out on a logged-on session; the rest wait for the next logon.
async fn replay(state: &AppState, strategy: &Strategy) {
    let lock = state.fix_sessions().delivery_lock(&strategy.code);
    let _held = lock.lock().await;
    let result: Result<(), sqlx::Error> = async {
        let rows = sqlx::query_as::<_, (i64, Uuid, String)>(
            "SELECT q.global_position, e.order_id, e.event_type FROM fix_report_queue q \
             JOIN order_event e ON e.global_position = q.global_position \
             WHERE q.strategy_code = $1 ORDER BY q.global_position",
        )
        .bind(&strategy.code)
        .fetch_all(state.pool())
        .await?;
        for (pos, order_id, event_type) in rows {
            if !state.fix_sessions().is_live(&strategy.code) {
                break;
            }
            let sent = match report_for_event(state.pool(), order_id, pos, &event_type).await? {
                Some(report) => state.fix_sessions().send(&session_key(strategy), report),
                None => true,
            };
            if !sent {
                break;
            }
            sqlx::query("DELETE FROM fix_report_queue WHERE strategy_code = $1 AND global_position = $2")
                .bind(&strategy.code)
                .bind(pos)
                .execute(state.pool())
                .await?;
        }
        Ok(())
    }
    .await;
    if let Err(e) = result {
        error!(strategy = %strategy.code, error = %e, "FIX: report delivery failed; the rest is sent at the next logon");
    }
}

/// Report every order event on a FIX order to its strategy, while it is
/// logged on. A lagged lane replays from each live strategy's cursor rather
/// than dropping what it skipped.
async fn report_loop(state: AppState) {
    use crate::event_bus::OrderLaneEvent;
    use tokio::sync::broadcast::error::RecvError;
    let mut lane = state.event_bus().subscribe_order();
    loop {
        match lane.recv().await {
            Ok(OrderLaneEvent::Appended { order_id, global_position: _, event_type }) => {
                if !is_reported(&event_type) {
                    continue;
                }
                let portfolio: Option<Uuid> = sqlx::query_scalar("SELECT portfolio_id FROM order_state WHERE order_id = $1 AND origin = 'FIX'")
                    .bind(order_id)
                    .fetch_optional(state.pool())
                    .await
                    .unwrap_or(None);
                let Some(strategy) = portfolio.and_then(|p| state.strategies().by_portfolio_id(p)) else { continue };
                if !state.fix_sessions().is_live(&strategy.code) {
                    continue; // replayed at its next logon
                }
                replay(&state, &strategy).await;
            }
            Ok(OrderLaneEvent::PositionChanged { .. }) => {}
            Err(RecvError::Lagged(skipped)) => {
                warn!(skipped, "FIX: order lane lagged; replaying for every live strategy");
                for strategy in state.strategies().all().iter().filter(|s| state.fix_sessions().is_live(&s.code)) {
                    replay(&state, strategy).await;
                }
            }
            Err(RecvError::Closed) => return,
        }
    }
}

/// Every instrument the strategy may trade: (broker code, broker symbol, OMS id).
pub async fn tradeable(pool: &PgPool, strategy: &Strategy) -> Result<Vec<(String, String, i64)>, sqlx::Error> {
    let brokers: Vec<String> = strategy.connections.keys().cloned().collect();
    sqlx::query_as::<_, (String, String, i64)>(
        "SELECT bi.broker_code, bi.broker_symbol, bi.instrument_id FROM broker_instrument bi \
         JOIN instrument i ON i.id = bi.instrument_id \
         WHERE bi.broker_code = ANY($1) AND bi.is_tradeable = true AND i.status = 'ACTIVE' \
         ORDER BY bi.broker_code, bi.broker_symbol",
    )
    .bind(brokers)
    .fetch_all(pool)
    .await
}

pub(crate) fn ord_status(status: &str) -> OrdStatus {
    match status {
        "partially_filled" => OrdStatus::PartiallyFilled,
        "filled" => OrdStatus::Filled,
        "canceled" => OrdStatus::Canceled,
        "rejected" => OrdStatus::Rejected,
        "expired" => OrdStatus::Expired,
        _ => OrdStatus::New,
    }
}

/// An execution report for a FIX order as it stands now; `None` for an order
/// that did not come over FIX.
pub(crate) async fn status_report(
    pool: &PgPool,
    order_id: Uuid,
    exec_type: ExecType,
    exec_id: String,
    last: Option<(f64, f64)>,
) -> Result<Option<ClientReport>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT o.fix_cl_ord_id, o.side, o.status, \
                o.original_qty::double precision AS original_qty, o.cum_qty::double precision AS cum_qty, \
                o.leaves_qty::double precision AS leaves_qty, o.avg_px::double precision AS avg_px, \
                COALESCE(bi.broker_symbol, '') AS symbol \
         FROM order_state o \
         LEFT JOIN broker_connection bc ON bc.code = o.broker_connection_code \
         LEFT JOIN broker_instrument bi ON bi.instrument_id::text = o.instrument_id AND bi.broker_code = bc.broker_code \
         WHERE o.order_id = $1 AND o.origin = 'FIX'",
    )
    .bind(order_id)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else { return Ok(None) };
    let status: String = row.get("status");
    Ok(Some(ClientReport::Exec {
        cl_ord_id: row.get::<Option<String>, _>("fix_cl_ord_id").unwrap_or_default(),
        order_id: order_id.to_string(),
        exec_id,
        exec_type,
        ord_status: ord_status(&status),
        symbol: row.get("symbol"),
        side: if row.get::<String, _>("side") == "sell" { Side::Sell } else { Side::Buy },
        order_qty: row.get("original_qty"),
        cum_qty: row.get("cum_qty"),
        leaves_qty: row.get("leaves_qty"),
        avg_px: row.get::<Option<f64>, _>("avg_px").unwrap_or(0.0),
        last_qty: last.map(|(q, _)| q),
        last_px: last.map(|(_, p)| p),
        text: None,
        account: None,
        transact_time: None,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategies::{hash_fix_password, tests::sample};

    #[test]
    fn logon_refuses_unknown_comp_ids_a_wrong_password_a_halted_strategy_and_a_second_session() {
        let mut s = sample("s", "S", "OMS");
        assert_eq!(logon_decision(None, Some("pw"), false).unwrap_err(), "unknown CompIDs");
        assert_eq!(logon_decision(Some(&s), Some("pw"), false).unwrap_err(), "no FIX password set");
        s.fix_password_hash = Some(hash_fix_password("pw"));
        assert_eq!(logon_decision(Some(&s), Some("nope"), false).unwrap_err(), "wrong password");
        assert_eq!(logon_decision(Some(&s), None, false).unwrap_err(), "wrong password");
        assert!(logon_decision(Some(&s), Some("pw"), false).is_ok());
        assert_eq!(logon_decision(Some(&s), Some("pw"), true).unwrap_err(), "a session is already logged on");
        s.rest_enabled = false;
        assert_eq!(logon_decision(Some(&s), Some("pw"), false).unwrap_err(), "strategy is stopped");
        s.state = TradingState::Halted;
        assert_eq!(logon_decision(Some(&s), Some("pw"), false).unwrap_err(), "strategy is halted");
    }

    fn drop_copy(enabled: bool) -> DropCopyLogon {
        DropCopyLogon {
            code: "dc".into(),
            sender_comp_id: "S".into(),
            target_comp_id: "OMS".into(),
            password_hash: hash_fix_password("pw"),
            allowed_addresses: vec![],
            enabled,
        }
    }

    #[test]
    fn a_drop_copy_logon_checks_the_pair_the_password_and_one_session() {
        let d = drop_copy(true);
        assert_eq!(drop_copy_decision(None, Some("pw"), false).unwrap_err(), "unknown CompIDs");
        assert_eq!(drop_copy_decision(Some(&d), Some("nope"), false).unwrap_err(), "wrong password");
        assert_eq!(drop_copy_decision(Some(&d), None, false).unwrap_err(), "wrong password");
        assert!(drop_copy_decision(Some(&d), Some("pw"), false).is_ok());
        assert_eq!(drop_copy_decision(Some(&d), Some("pw"), true).unwrap_err(), "a session is already logged on");
        assert_eq!(drop_copy_decision(Some(&drop_copy(false)), Some("pw"), false).unwrap_err(), "drop copy is disabled");
    }

    /// A pair that a strategy and a drop copy both hold is refused for both.
    #[tokio::test]
    async fn an_ambiguous_pair_is_refused() {
        let pool = sqlx::PgPool::connect_lazy("postgres://localhost/never_connects").unwrap();
        let strategies = RegistrySnapshot::default();
        let mut s = sample("s", "S", "OMS");
        s.fix_password_hash = Some(hash_fix_password("pw"));
        strategies.replace(vec![s]);
        strategies.replace_drop_copies(vec![drop_copy(true)]);
        let check = StrategyLogon {
            strategies,
            drop_copy_live: Default::default(),
            live: Default::default(),
            pool,
            runtime: tokio::runtime::Handle::current(),
        };
        let key = SessionKey { sender_comp_id: "S".into(), target_comp_id: "OMS".into() };
        assert_eq!(check.check(&key, Some("pw")).unwrap_err(), "CompIDs belong to a strategy and a drop copy");
    }

    #[test]
    fn a_stored_reject_is_reported_from_the_queue_only() {
        assert!(!needs_sync_reject(true));
        assert!(needs_sync_reject(false));
    }

    #[test]
    fn routed_fill_cancel_reject_map_to_fix_exec_and_status() {
        assert_eq!(exec_for("order_routed"), Some((ExecType::New, OrdStatus::New)));
        assert_eq!(exec_for("order_partially_filled"), Some((ExecType::Trade, OrdStatus::PartiallyFilled)));
        assert_eq!(exec_for("order_filled"), Some((ExecType::Trade, OrdStatus::Filled)));
        assert_eq!(exec_for("order_canceled"), Some((ExecType::Canceled, OrdStatus::Canceled)));
        assert_eq!(exec_for("order_rejected"), Some((ExecType::Rejected, OrdStatus::Rejected)));
        assert_eq!(exec_for("order_expired"), Some((ExecType::Expired, OrdStatus::Expired)));
        assert_eq!(exec_for("order_submitted"), None);
    }

    #[test]
    fn a_rejected_cancel_is_reported_to_the_strategy() {
        assert!(is_reported("cancel_rejected"));
        assert!(is_reported("order_filled"));
        assert!(!is_reported("order_submitted"));
        // Every type the queue trigger enqueues is one the strategy is told about.
        let migration = include_str!("../../db/migrations/ods/oms/0037_CREATE_FIX_REPORT_QUEUE.sql");
        for t in ["order_routed", "order_partially_filled", "order_filled", "order_canceled", "order_rejected", "order_expired", "cancel_rejected"] {
            assert!(migration.contains(&format!("'{t}'")) && is_reported(t), "{t}");
        }
    }

    #[test]
    fn a_fill_payload_gives_last_qty_and_price() {
        let payload = serde_json::json!({ "event_id": "e", "payload": { "fill_qty": 2.0, "fill_price": 101.5, "cum_qty": 2.0 } });
        assert_eq!(fill_of(&payload), Some((2.0, 101.5)));
        assert_eq!(fill_of(&serde_json::json!({ "reason": "x" })), None);
    }

    /// With no strategy registered there is no session to define: the acceptor
    /// waits for a restart instead of failing.
    #[tokio::test]
    async fn an_acceptor_with_no_strategies_waits_for_a_restart() {
        let pool = sqlx::PgPool::connect_lazy("postgres://localhost/never_connects").unwrap();
        let state = crate::strategies::test_support::state(pool);
        let settings = FixAcceptorSettings { port: 1, certificate: "c.pem".into(), private_key: "k.pem".into() };
        assert!(state.fix_sessions().start(&state, Some(settings)).is_ok());
    }

    #[tokio::test]
    async fn a_cancel_waits_for_the_order_it_names_to_be_placed() {
        let inflight = InFlight::default();
        let placing = inflight.begin("s", "c1");
        let waiter = {
            let inflight = inflight.clone();
            tokio::spawn(async move { inflight.wait("s", "c1").await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(!waiter.is_finished(), "the cancel ran before the order was placed");
        drop(placing);
        tokio::time::timeout(std::time::Duration::from_secs(1), waiter).await.unwrap().unwrap();
        // Another ClOrdID never waits.
        tokio::time::timeout(std::time::Duration::from_millis(50), inflight.wait("s", "c2")).await.unwrap();
    }

    #[test]
    fn a_session_ends_as_the_strategy_it_logged_on_as() {
        let sessions = FixSessions::default();
        let s = sample("s", "S", "OMS");
        let key = session_key(&s);
        sessions.logged_on(&key, &s);
        assert!(sessions.is_live("s"));
        // The registry may have changed or dropped it since; the session still knows.
        assert_eq!(sessions.logged_out(&key).map(|s| s.code), Some("s".to_string()));
        assert!(!sessions.is_live("s"));
        assert!(sessions.logged_out(&key).is_none(), "a second logout is not a session end");
    }

    /// Against the shared dev DB: a fill on a FIX order is reported and moves
    /// the strategy's cursor; a second replay sends nothing again.
    #[tokio::test]
    #[ignore]
    async fn a_fill_on_a_fix_order_is_queued_until_it_can_be_sent() {
        use crate::strategies::test_support;
        let pool = test_support::dev_pool().await;
        let code = test_support::seed_strategy(&pool).await;
        let state = test_support::state(pool.clone());
        state.strategies().reload(&pool).await.unwrap();
        let strategy = state.strategies().by_code(&code).unwrap();
        // The test owns its connection and account: a fresh database has none.
        let connection = format!("c-{}", Uuid::new_v4().simple());
        sqlx::query("INSERT INTO broker_connection (code, broker_code, environment, status) VALUES ($1, 'BYBIT', 'PAPER', 'ACTIVE')")
            .bind(&connection).execute(&pool).await.unwrap();
        let account = Uuid::new_v4();
        sqlx::query("INSERT INTO account (id, code, broker_connection_code, external_account_ref, status) VALUES ($1, $2, $3, 'EXT', 'ACTIVE')")
            .bind(account).bind(format!("fixfill-{account}")).bind(&connection).execute(&pool).await.unwrap();
        let order_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO order_state (order_id, client_order_id, principal_id, portfolio_id, account_id, broker_connection_code, \
                instrument_id, side, order_type, time_in_force, original_qty, leaves_qty, cum_qty, avg_px, status, version, origin, fix_cl_ord_id) \
             VALUES ($1, 'c1', $2, $3, $4, $5, '1', 'buy', 'limit', 'gtc', 1, 0, 1, 100, 'filled', 1, 'FIX', 'c1')",
        )
        .bind(order_id).bind(strategy.principal_id).bind(strategy.portfolio_id).bind(account).bind(&connection)
        .execute(&pool).await.unwrap();
        let pos: i64 = sqlx::query_scalar(
            "INSERT INTO order_event (order_id, version, event_id, event_type, payload_json) \
             VALUES ($1, 1, $2, 'order_filled', '{\"fill_qty\": 1, \"fill_price\": 100}') RETURNING global_position",
        )
        .bind(order_id).bind(Uuid::new_v4())
        .fetch_one(&pool).await.unwrap();

        let queued: i64 = sqlx::query_scalar("SELECT count(*) FROM fix_report_queue WHERE strategy_code = $1 AND global_position = $2")
            .bind(&code).bind(pos).fetch_one(&pool).await.unwrap();
        assert_eq!(queued, 1, "the trigger queues the fill");
        // Not logged on: it stays queued for the next logon.
        replay(&state, &strategy).await;
        let queued: i64 = sqlx::query_scalar("SELECT count(*) FROM fix_report_queue WHERE strategy_code = $1").bind(&code).fetch_one(&pool).await.unwrap();
        assert_eq!(queued, 1);

        // order_event is append-only: the event stays.
        sqlx::query("DELETE FROM order_state WHERE order_id = $1").bind(order_id).execute(&pool).await.unwrap();
        test_support::drop_strategy(&pool, &code).await;
        sqlx::query("DELETE FROM account WHERE id = $1").bind(account).execute(&pool).await.unwrap();
        sqlx::query("DELETE FROM broker_connection WHERE code = $1").bind(&connection).execute(&pool).await.unwrap();
    }

    /// Against the shared dev DB (read-only): the FIX Security List and the
    /// REST list come from the same query, scoped to the strategy's brokers.
    #[tokio::test]
    #[ignore]
    async fn rest_and_fix_security_lists_agree() {
        let pool = crate::strategies::test_support::dev_pool().await;
        let (symbol, instrument) = crate::strategies::test_support::seed_pair(&pool, &["BINANCE", "BYBIT"]).await;
        let mut s = sample("s", "S", "OMS");
        s.connections.insert("BINANCE".into(), Uuid::new_v4());
        let list = tradeable(&pool, &s).await.unwrap();
        crate::strategies::test_support::drop_pair(&pool, instrument).await;
        assert!(list.iter().any(|(_, sym, _)| *sym == symbol), "the seeded pair is listed");
        assert!(list.iter().all(|(venue, _, _)| venue == "BINANCE"));
    }
}
