//! The message contract between the core and the connectors.
//!
//! Connectors only report what a venue did, as venue events in [`GatewayMsg::Venue`].
//! The order engine is the only place that books them.
//! All types here are plain data, so this line could become a network link.

use std::sync::Arc;

use tokio::sync::{mpsc, oneshot};
use tracing::error;
use uuid::Uuid;

use crate::adapter::InstrumentProvider;
use crate::venue_event::VenueEvent;

/// Queue size toward the engine. When it is full, connectors wait and never drop a message.
/// A stalled engine slows the streams down. It does not lose a fill.
pub const ENGINE_CHANNEL_CAPACITY: usize = 4096;

/// A message from a connector to the engine.
pub enum GatewayMsg {
    /// The venue refused our order at submission, in the same call.
    /// No venue event reports it, so the engine rejects the order.
    Reject { order_id: Uuid, reason: String, actor: &'static str },
    /// A venue event, with the code of the connection that reported it.
    /// `instruments` lets ingest resolve a symbol that the OMS does not know yet.
    /// `reply`, if set, receives the outcome after the engine applies the event.
    /// A pull waits on it.
    Venue {
        connection: String,
        event: VenueEvent,
        instruments: Option<Arc<dyn InstrumentProvider>>,
        reply: Option<VenueReply>,
    },
}

/// The result of ingesting one venue event, as the sender sees it.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct IngestOutcome {
    /// The venue reports more executed quantity than the OMS booked. Pull the fills.
    pub fill_gap: bool,
    /// The event is already booked. Nothing was written.
    pub duplicate: bool,
    /// The event is not booked. The engine records a break for a person to resolve.
    pub broken: bool,
}

/// Where the engine answers a `GatewayMsg::Venue`. `Err` is the ingest error as text.
pub type VenueReply = oneshot::Sender<Result<IngestOutcome, String>>;

/// A connector's handle to the engine.
#[derive(Clone)]
pub struct EngineHandle(mpsc::Sender<GatewayMsg>);

impl EngineHandle {
    pub fn new() -> (Self, mpsc::Receiver<GatewayMsg>) {
        let (tx, rx) = mpsc::channel(ENGINE_CHANNEL_CAPACITY);
        (Self(tx), rx)
    }

    /// Rejects a stored order that the venue refused at submission.
    pub async fn reject(&self, order_id: Uuid, reason: String, actor: &'static str) {
        if self.0.send(GatewayMsg::Reject { order_id, reason, actor }).await.is_err() {
            error!(order_id = %order_id, "order engine is gone; reject not booked");
        }
    }

    /// Sends the event and does not wait for the outcome.
    pub async fn venue(&self, connection: &str, event: VenueEvent) {
        self.venue_send(connection, event, None, None).await;
    }

    pub async fn venue_send(
        &self,
        connection: &str,
        event: VenueEvent,
        instruments: Option<Arc<dyn InstrumentProvider>>,
        reply: Option<VenueReply>,
    ) {
        let msg = GatewayMsg::Venue { connection: connection.to_string(), event, instruments, reply };
        if self.0.send(msg).await.is_err() {
            error!(connection, "order engine is gone; venue event dropped");
        }
    }

    /// Sends the event and waits until the engine books it or fails.
    pub async fn venue_ack(
        &self,
        connection: &str,
        event: VenueEvent,
        instruments: Option<Arc<dyn InstrumentProvider>>,
    ) -> Result<IngestOutcome, String> {
        let (tx, rx) = oneshot::channel();
        self.venue_send(connection, event, instruments, Some(tx)).await;
        rx.await.unwrap_or_else(|_| Err("order engine dropped the venue event".into()))
    }
}

/// An order that the broker reports as open, in one form for all transports.
#[derive(Debug, Clone, PartialEq)]
pub struct BrokerOpenOrder {
    /// Our order UUID (the client order id that we sent).
    pub client_order_id: String,
    /// The venue's id for the order.
    pub venue_order_id: String,
    pub symbol: String,
    pub executed_qty: f64,
}

/// How the broker says an order that is no longer open ended. `order_status` returns it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BrokerOrderOutcome {
    Filled,
    Canceled,
    Rejected,
    /// Still open at the broker. This should not happen on the ResolveTerminal path.
    Working,
}

/// The current state of one order at the broker.
/// Recon fetches it on demand for an OMS order that left the open-order snapshot.
#[derive(Debug, Clone, PartialEq)]
pub struct BrokerOrderState {
    pub outcome: BrokerOrderOutcome,
    pub executed_qty: f64,
    pub avg_px: f64,
}
