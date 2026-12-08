//! What an algo parent shows: progress from its children, and the algo block of the order views.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use super::schedule::slippage_bps;
use crate::domain::orders::state::OrderSide;

/// The algo block of an order view. The numbers are read when asked, not stored.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct AlgoView {
    /// `twap`, `vwap` or `pov`.
    pub kind: String,
    /// `pending_approval`, `running`, `done`, `ended` or `canceled`.
    pub state: String,
    pub start_at: DateTime<Utc>,
    pub end_at: DateTime<Utc>,
    pub slice_secs: i64,
    pub participation: Option<f64>,
    pub complete_at_end: bool,
    /// The price when the algo was placed (or approved). Slippage is measured against it.
    pub arrival_px: f64,
    pub curve_source: Option<String>,
    /// Filled quantity over order quantity, 0 to 1.
    pub progress: f64,
    pub filled_qty: f64,
    /// Quantity left on the open child orders.
    pub working_qty: f64,
    pub avg_px: Option<f64>,
    /// Cost against the arrival price in bps (positive is a cost). `None` until a fill.
    pub slippage_bps: Option<f64>,
    /// Slices sent as a child order (refused slices are not counted).
    pub slices_sent: i64,
    pub reason: Option<String>,
}

/// The parent's fill from its children: total quantity and the quantity-weighted average price.
/// A child cancelled with a fill keeps its fill. The sum runs in NUMERIC, so it is exact.
pub async fn progress(conn: &mut PgConnection, parent: Uuid) -> Result<(f64, Option<f64>), sqlx::Error> {
    sqlx::query_as(
        "SELECT COALESCE(SUM(cum_qty), 0)::float8, (SUM(cum_qty * avg_px) / NULLIF(SUM(cum_qty), 0))::float8 \
         FROM order_state WHERE parent_order_id = $1 AND contingency = 'algo' AND cum_qty > 0",
    )
    .bind(parent)
    .fetch_one(conn)
    .await
}

pub async fn load(conn: &mut PgConnection, order_id: Uuid) -> Result<Option<AlgoView>, sqlx::Error> {
    Ok(load_many(conn, &[order_id]).await?.remove(&order_id))
}

/// The views of the algo parents among `ids`, in one query. Other ids have no entry.
pub async fn load_many(conn: &mut PgConnection, ids: &[Uuid]) -> Result<HashMap<Uuid, AlgoView>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT a.order_id, a.kind, a.state, a.start_at, a.end_at, a.slice_secs, a.participation, a.complete_at_end, \
                a.arrival_px, a.curve_source, a.reason, o.side, o.original_qty::float8 AS original_qty, \
                o.cum_qty::float8 AS cum_qty, o.avg_px::float8 AS avg_px, \
                COALESCE((SELECT SUM(c.leaves_qty) FROM order_state c WHERE c.parent_order_id = a.order_id \
                    AND c.contingency = 'algo' AND c.status NOT IN ('filled', 'canceled', 'rejected', 'expired')), 0)::float8 AS working, \
                (SELECT count(*) FROM algo_slice s WHERE s.order_id = a.order_id AND s.refused IS NULL) AS slices \
         FROM algo_order a JOIN order_state o ON o.order_id = a.order_id WHERE a.order_id = ANY($1)",
    )
    .bind(ids)
    .fetch_all(conn)
    .await?;
    let mut out = HashMap::with_capacity(rows.len());
    for r in rows {
        let side = match r.get::<String, _>("side").as_str() {
            "sell" => OrderSide::Sell,
            _ => OrderSide::Buy,
        };
        let (qty, cum, avg_px, arrival_px): (f64, f64, Option<f64>, f64) =
            (r.get("original_qty"), r.get("cum_qty"), r.get("avg_px"), r.get("arrival_px"));
        out.insert(
            r.get("order_id"),
            AlgoView {
                kind: r.get("kind"),
                state: r.get("state"),
                start_at: r.get("start_at"),
                end_at: r.get("end_at"),
                slice_secs: i64::from(r.get::<i32, _>("slice_secs")),
                participation: r.get("participation"),
                complete_at_end: r.get("complete_at_end"),
                arrival_px,
                curve_source: r.get("curve_source"),
                progress: if qty > 0.0 { (cum / qty).clamp(0.0, 1.0) } else { 0.0 },
                filled_qty: cum,
                working_qty: r.get("working"),
                avg_px,
                slippage_bps: if cum > 0.0 { avg_px.and_then(|a| slippage_bps(side, a, arrival_px)) } else { None },
                slices_sent: r.get("slices"),
                reason: r.get("reason"),
            },
        );
    }
    Ok(out)
}
