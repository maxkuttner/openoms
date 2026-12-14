//! `FixBrokerAdapter` — the outbound half. Implements the existing
//! [`BrokerAdapter`] trait so order routing in `handlers.rs` is unchanged: the
//! registry hands back this adapter and calls `submit_order`/`cancel_order`.
//!
//! Sends go out through QuickFIX's `send_to_target` (a free function keyed by
//! `SessionId`, needing no initiator handle). The ack comes back asynchronously
//! on a session thread via [`FixApplication`], which resolves the oneshot this
//! adapter registered under the order's `ClOrdID`.

use std::time::Duration;

use quickfix::{send_to_target, FieldMap, Message, SessionId};
use tokio::sync::oneshot;
use tracing::{info, warn};
use uuid::Uuid;

use crate::adapter::{
    BrokerAdapter, BrokerError, BrokerOrderRequest, BrokerOrderResponse,
};
use crate::fix::app::{PendingAcks, PendingSnapshots, PendingStatus, SnapshotWaiter};
use crate::fix::dialect::{order_state_from_status_reply, snapshot_updates, tag, FixDialect, StatusReport};
use crate::contract::{BrokerOpenOrder, BrokerOrderState};

use std::sync::Arc;

/// How long `submit_order` waits for the broker's ack before giving up. The order
/// isn't lost — a late ack/fill still reaches the order engine;
/// this only bounds the synchronous submit call.
const ACK_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a mass-status snapshot / single order-status waits for the broker before
/// giving up. A venue that doesn't answer 35=AF (e.g. an older gateway) simply causes
/// `open_orders` to time out and reconciliation to be skipped that cycle.
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(10);
const STATUS_TIMEOUT: Duration = Duration::from_secs(5);

pub struct FixBrokerAdapter {
    dialect: Arc<dyn FixDialect>,
    pending: PendingAcks,
    snapshots: PendingSnapshots,
    statuses: PendingStatus,
    // SessionId components — rebuilt per send rather than held, so no FFI handle
    // crosses threads.
    begin_string: String,
    sender_comp_id: String,
    target_comp_id: String,
}

impl FixBrokerAdapter {
    pub fn new(
        dialect: Arc<dyn FixDialect>,
        pending: PendingAcks,
        snapshots: PendingSnapshots,
        statuses: PendingStatus,
        sender_comp_id: String,
        target_comp_id: String,
    ) -> Self {
        Self {
            begin_string: dialect.begin_string().to_string(),
            dialect,
            pending,
            snapshots,
            statuses,
            sender_comp_id,
            target_comp_id,
        }
    }

    fn session_id(&self) -> Result<SessionId, BrokerError> {
        SessionId::try_new(&self.begin_string, &self.sender_comp_id, &self.target_comp_id, "")
            .map_err(|e| BrokerError::NotConfigured(format!("bad FIX session id: {e}")))
    }

    /// Send a pre-built message to this session's target. Synchronous so the non-Send
    /// QuickFIX `Message`/`SessionId` never live across an `.await`.
    fn send(&self, msg: Message) -> Result<(), BrokerError> {
        let session = self.session_id()?;
        send_to_target(msg, &session).map_err(|e| BrokerError::Network(format!("FIX send failed: {e}")))
    }

    /// Build and send the `NewOrderSingle`. Kept synchronous so the non-`Send`
    /// QuickFIX `Message`/`SessionId` never live across the ack `.await`.
    fn send_new_order(&self, req: &BrokerOrderRequest) -> Result<(), BrokerError> {
        let mut msg = self.dialect.build_new_order_single(req)?;
        msg.set_field(tag::CL_ORD_ID, req.order_id.as_str())
            .map_err(|e| BrokerError::Network(format!("set ClOrdID: {e}")))?;
        self.send(msg)
    }

    /// Every order's status report from an Order Mass Status Request (35=AF).
    /// Register the collector before sending so a fast reply can't race us.
    async fn mass_status(&self) -> Result<Vec<StatusReport>, BrokerError> {
        let req_id = Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        {
            let mut map = self
                .snapshots
                .lock()
                .map_err(|_| BrokerError::Network("snapshots lock poisoned".into()))?;
            map.insert(req_id.clone(), SnapshotWaiter { acc: Vec::new(), tx });
        }

        let sent = self.dialect.build_mass_status_request(&req_id).and_then(|m| self.send(m));
        await_correlated_reply(
            rx,
            sent,
            SNAPSHOT_TIMEOUT,
            "timed out waiting for FIX mass-status snapshot",
            || {
                self.snapshots.lock().ok().and_then(|mut m| m.remove(&req_id));
            },
        )
        .await
    }

    /// Build and send an `OrderCancelRequest`. Synchronous for the same reason as
    /// [`send_new_order`].
    fn send_cancel(&self, external_order_id: &str, symbol: &str) -> Result<(), BrokerError> {
        self.send(self.dialect.build_cancel(external_order_id, symbol)?)
    }
}

/// The FIX request/reply dance shared by `open_orders` and `order_status`: the waiter
/// is already registered (its `rx` passed in). Send the request; on send error or
/// reply timeout, run `cleanup` to drop the orphaned waiter. Keeps the non-`Send`
/// send synchronous (the `Message` is built and sent before any `.await`).
async fn await_correlated_reply<T>(
    rx: oneshot::Receiver<T>,
    sent: Result<(), BrokerError>,
    timeout: Duration,
    timeout_msg: &'static str,
    cleanup: impl FnOnce(),
) -> Result<T, BrokerError> {
    if let Err(e) = sent {
        cleanup();
        return Err(e);
    }
    match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(v)) => Ok(v),
        _ => {
            cleanup();
            Err(BrokerError::Network(timeout_msg.into()))
        }
    }
}

#[async_trait::async_trait]
impl BrokerAdapter for FixBrokerAdapter {
    async fn submit_order(&self, req: &BrokerOrderRequest) -> Result<BrokerOrderResponse, BrokerError> {
        crate::adapter::refuse_legs(req, self.dialect.venue())?;
        crate::adapter::refuse_flags(req, self.dialect.venue())?;
        // Register the ack waiter before sending, so a fast ack can't race us.
        let (tx, rx) = oneshot::channel();
        {
            let mut map = self
                .pending
                .lock()
                .map_err(|_| BrokerError::Network("pending-acks lock poisoned".into()))?;
            map.insert(req.order_id.clone(), tx);
        }

        info!(venue = self.dialect.venue(), order_id = %req.order_id, symbol = %req.symbol, "submitting order over FIX");
        // All non-Send QuickFIX handles live and die inside this sync call.
        if let Err(e) = self.send_new_order(req) {
            self.pending.lock().ok().and_then(|mut m| m.remove(&req.order_id));
            return Err(e);
        }

        match tokio::time::timeout(ACK_TIMEOUT, rx).await {
            Ok(Ok(Ok(external_order_id))) => Ok(BrokerOrderResponse { external_order_id }),
            Ok(Ok(Err(reason))) => Err(BrokerError::BrokerRejected(reason)),
            // Sender dropped without sending — should not happen, treat as network.
            Ok(Err(_)) => Err(BrokerError::Network("FIX ack channel dropped".into())),
            Err(_) => {
                self.pending.lock().ok().and_then(|mut m| m.remove(&req.order_id));
                warn!(venue = self.dialect.venue(), order_id = %req.order_id, "FIX ack timed out");
                Err(BrokerError::Network("timed out waiting for FIX ack".into()))
            }
        }
    }

    async fn cancel_order(&self, external_order_id: &str, symbol: &str) -> Result<(), BrokerError> {
        // Sync send; the resulting ExecutionReport (Canceled) arrives asynchronously
        // and is booked by the order engine, mirroring the WS cancel path.
        self.send_cancel(external_order_id, symbol)
    }

    /// Snapshot open orders via an Order Mass Status Request (35=AF). Register the
    /// collector before sending so a fast reply can't race us, then await the batch.
    /// (Venues with no FIX open-orders message are handled by composing a REST reader
    /// via [`crate::adapter::SplitAdapter`], not by branching here.)
    async fn open_orders(&self) -> Result<Vec<BrokerOpenOrder>, BrokerError> {
        Ok(self.mass_status().await?.iter().filter_map(StatusReport::to_open_order).collect())
    }

    /// Resolve one order's state via an Order Status Request (35=H), correlated on
    /// `ClOrdID` (our order UUID).
    async fn order_status(
        &self,
        client_order_id: &str,
        external_order_id: &str,
        symbol: &str,
    ) -> Result<BrokerOrderState, BrokerError> {
        let (tx, rx) = oneshot::channel();
        {
            let mut map = self
                .statuses
                .lock()
                .map_err(|_| BrokerError::Network("statuses lock poisoned".into()))?;
            map.insert(client_order_id.to_string(), tx);
        }

        let sent = self
            .dialect
            .build_order_status_request(client_order_id, external_order_id, symbol)
            .and_then(|m| self.send(m));
        let reply = await_correlated_reply(
            rx,
            sent,
            STATUS_TIMEOUT,
            "timed out waiting for FIX order status",
            || {
                self.statuses.lock().ok().and_then(|mut m| m.remove(client_order_id));
            },
        )
        .await?;
        order_state_from_status_reply(&reply, external_order_id)
    }
}

/// The pull side for a FIX session with no REST twin (IBKR FIX). FIX here has
/// no execution-history query, so `fills_since` is always an empty page and
/// the EOD sweep finds nothing (`max_history` zero); what this gives the
/// reconciler is the 35=AF open-order snapshot on every (re)logon and timer,
/// so orders closed while the session was down are resolved (35=H) and their
/// fill gap shows.
#[async_trait::async_trait]
impl crate::venue_event::ExecutionSource for FixBrokerAdapter {
    async fn fills_since(
        &self,
        _account_ref: &str,
        _scope: &str,
        _from: Option<&crate::venue_event::Cursor>,
        _since: chrono::DateTime<chrono::Utc>,
    ) -> Result<crate::venue_event::PullPage, BrokerError> {
        Ok(crate::venue_event::PullPage { fills: Vec::new(), next: crate::venue_event::Cursor(String::new()), more: false })
    }

    async fn open_order_snapshot(&self, account_ref: &str) -> Result<Vec<crate::venue_event::VenueOrderUpdate>, BrokerError> {
        Ok(snapshot_updates(&self.mass_status().await?, account_ref))
    }

    async fn scopes(&self, _account_ref: &str) -> Result<Vec<String>, BrokerError> {
        Ok(vec![String::new()])
    }

    fn hints(&self) -> crate::venue_event::PullHints {
        crate::venue_event::PullHints { intraday_secs: 300, max_history: Some(chrono::Duration::zero()), per_symbol: false }
    }
}
