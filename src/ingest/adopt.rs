//! Adopting a venue order the OMS did not place: its instrument (added from
//! the broker's catalog when missing), its owner, and its observe command.

use sqlx::{PgConnection, PgPool};
use tracing::info;
use uuid::Uuid;

use gateway::adapter::{BrokerInstrument, InstrumentProvider};
use gateway::venue_event::{VenueEvent, VenueFill, VenueOrderStatus};

use super::apply::IngestError;
use crate::domain::orders::commands::{ObserveOrder, OrderCommand};
use crate::domain::orders::state::{OrderSide, OrderStatus, OrderType, TimeInForce};

/// Observe an order the OMS did not place, as the venue reports it so far:
/// an update's status, quantity and cum, or a first-seen fill's (partially
/// filled, sized by the fill). Fills book only from fill events.
pub(super) fn observe(
    order_id: Uuid,
    portfolio_id: Uuid,
    account: Uuid,
    instrument: i64,
    venue: &str,
    event: &VenueEvent,
) -> OrderCommand {
    let (client, venue_order_id, buy, order_type, limit, stop, qty, status, venue_cum, created) = match event {
        VenueEvent::Fill(VenueFill { client_order_id, venue_order_id, buy, price, qty, .. }) => (
            client_order_id,
            venue_order_id,
            *buy,
            OrderType::Limit,
            Some(*price),
            None,
            *qty,
            OrderStatus::PartiallyFilled,
            *qty,
            None,
        ),
        VenueEvent::Order(o) => {
            let ty = venue_order_type(&o.order_type);
            let status = match &o.status {
                VenueOrderStatus::Working if o.cum_qty > 0.0 => OrderStatus::PartiallyFilled,
                VenueOrderStatus::Working => OrderStatus::Routed,
                VenueOrderStatus::Filled => OrderStatus::Filled,
                VenueOrderStatus::Canceled => OrderStatus::Canceled,
                VenueOrderStatus::Rejected { .. } => OrderStatus::Rejected,
                VenueOrderStatus::Expired => OrderStatus::Expired,
            };
            (
                &o.client_order_id,
                &o.venue_order_id,
                o.buy,
                ty,
                if matches!(ty, OrderType::Market | OrderType::Stop) { None } else { o.limit_px },
                if matches!(ty, OrderType::Stop | OrderType::StopLimit) { o.stop_px } else { None },
                o.qty,
                status,
                o.cum_qty.clamp(0.0, o.qty),
                o.created_at,
            )
        }
        _ => unreachable!("only orders and fills are adopted"),
    };
    OrderCommand::ObserveOrder(ObserveOrder {
        order_id: order_id.to_string(),
        client_order_id: client.clone().unwrap_or_else(|| venue_order_id.clone()),
        portfolio_id: portfolio_id.to_string(),
        account_id: account.to_string(),
        instrument_id: instrument.to_string(),
        side: if buy { OrderSide::Buy } else { OrderSide::Sell },
        order_type,
        time_in_force: TimeInForce::Gtc,
        limit_price: limit,
        stop_price: stop,
        quantity: qty,
        venue: venue.into(),
        external_order_id: venue_order_id.clone(),
        observed_status: status,
        venue_cum_qty: venue_cum,
        venue_created_at: created,
    })
}

/// The order type of a venue order; anything but market and the stops is a limit.
fn venue_order_type(s: &str) -> OrderType {
    match s.to_ascii_lowercase().as_str() {
        "market" => OrderType::Market,
        "stop" => OrderType::Stop,
        "stop_limit" => OrderType::StopLimit,
        _ => OrderType::Limit,
    }
}

/// Who an adopted order belongs to: the book's strategy, else someone who may
/// trade the book, else the first administrator.
/// A reported strategy has no principal of its own, so its owner is used.
pub(super) async fn owner(conn: &mut PgConnection, portfolio_id: Uuid) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT id FROM ( \
            SELECT COALESCE(principal_id, owner_principal_id) AS id, 1 AS rank, now() AS at FROM strategy WHERE portfolio_id = $1 \
            UNION ALL SELECT principal_id, 2, created_at FROM principal_portfolio_grant \
                WHERE portfolio_id = $1 AND can_trade \
            UNION ALL SELECT principal_id, 3, granted_at FROM principal_admin \
         ) c ORDER BY rank, at LIMIT 1",
    )
    .bind(portfolio_id)
    .fetch_optional(conn)
    .await
}

/// One instrument as a catalog provider, to add a symbol the catalog lacks.
struct OneInstrument(std::sync::Mutex<Option<BrokerInstrument>>);

#[async_trait::async_trait]
impl InstrumentProvider for OneInstrument {
    async fn list_instruments(&self) -> Result<Vec<BrokerInstrument>, gateway::adapter::BrokerError> {
        Ok(self.0.lock().unwrap().take().into_iter().collect())
    }
}

struct Quiet;

impl crate::setup::brokers::LoadProgress for Quiet {
    fn progress(&self, _: i64, _: i64) {}
    fn log(&self, _: &str, _: &str) {}
}

async fn instrument_id(pool: &PgPool, broker: &str, symbol: &str) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar("SELECT instrument_id FROM broker_instrument WHERE broker_symbol = $1 AND broker_code = $2")
        .bind(symbol)
        .bind(broker)
        .fetch_optional(pool)
        .await
}

/// The catalog's instrument for the broker's `symbol`, added from the broker's
/// own catalog when missing. `None` when the broker does not list it (or there
/// is no catalog to ask).
pub async fn ensure_instrument(
    pool: &PgPool,
    broker: &str,
    provider: Option<&dyn InstrumentProvider>,
    symbol: &str,
) -> Result<Option<i64>, IngestError> {
    if let Some(id) = instrument_id(pool, broker, symbol).await? {
        return Ok(Some(id));
    }
    let Some(provider) = provider else { return Ok(None) };
    let listed = provider.list_instruments().await.map_err(|e| IngestError::Other(e.to_string()))?;
    let Some(found) = listed.into_iter().find(|i| i.broker_symbol == symbol) else { return Ok(None) };
    let Some(b) = crate::setup::brokers::Broker::by_code(broker) else { return Ok(None) };
    crate::setup::brokers::load_universe(pool, b, &OneInstrument(std::sync::Mutex::new(Some(found))), &Quiet)
        .await
        .map_err(|e| IngestError::Other(e.to_string()))?;
    info!(broker, symbol, "ingest: added an instrument the catalog did not have");
    Ok(instrument_id(pool, broker, symbol).await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gateway::venue_event::VenueOrderUpdate;

    fn venue_order(order_type: &str, limit_px: Option<f64>, stop_px: Option<f64>) -> VenueEvent {
        VenueEvent::Order(VenueOrderUpdate {
            venue_order_id: "v-1".into(),
            parent_venue_order_id: None,
            client_order_id: None,
            account_ref: "acct".into(),
            symbol: "AAPL".into(),
            buy: false,
            order_type: order_type.into(),
            qty: 5.0,
            limit_px,
            stop_px,
            status: VenueOrderStatus::Working,
            cum_qty: 0.0,
            ts: None,
            created_at: None,
        })
    }

    fn observed(order_type: &str, limit_px: Option<f64>, stop_px: Option<f64>) -> ObserveOrder {
        let id = Uuid::nil();
        match observe(id, id, id, 1, "ALPACA", &venue_order(order_type, limit_px, stop_px)) {
            OrderCommand::ObserveOrder(o) => o,
            _ => unreachable!(),
        }
    }

    #[test]
    fn an_observed_stop_keeps_its_type_and_stop_price() {
        let o = observed("stop", None, Some(95.0));
        assert_eq!((o.order_type, o.limit_price, o.stop_price), (OrderType::Stop, None, Some(95.0)));
    }

    #[test]
    fn an_observed_stop_limit_keeps_both_prices() {
        let o = observed("stop_limit", Some(94.0), Some(95.0));
        assert_eq!((o.order_type, o.limit_price, o.stop_price), (OrderType::StopLimit, Some(94.0), Some(95.0)));
    }

    #[test]
    fn an_observed_limit_has_no_stop_price() {
        let o = observed("limit", Some(94.0), Some(95.0));
        assert_eq!((o.order_type, o.limit_price, o.stop_price), (OrderType::Limit, Some(94.0), None));
    }
}
