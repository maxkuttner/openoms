//! What is held and what has open orders, told to the market data gateway.
//!
//! The core's half of market data: it reads the held set and the listings of
//! open (non-terminal) orders from the database and keeps the gateway's
//! subscriptions in step with them (owners `held` at [`Priority::Held`] and
//! `orders` at [`Priority::Orders`]) — at start, on each order-lane event,
//! and at least every minute. Each pass also
//! seeds the source rows of venues listed since boot. Which feed covers
//! what, and the sessions themselves, are the gateway's (`gateway::md`).

use std::collections::{BTreeSet, HashMap};

use dataprovider::{InstrumentRef, Priority};
use gateway::connectors::ibkr_tws::feed::IbkrListing;
use gateway::md::closes::CloseSources;
use gateway::md::MdHandle;
use sqlx::PgPool;
use tokio::sync::broadcast;
use tokio::time::{sleep, Duration};
use tracing::{info, warn};

use crate::event_bus::OrderLaneEvent;
use crate::mark_router::PolicyHandle;

/// This loop's owner names on the market data gateway.
const HELD: &str = "held";
const ORDERS: &str = "orders";

/// The backstop re-read interval, for positions this process didn't see change.
const IDLE_RECHECK_SECS: u64 = 60;

/// Every held instrument, with what a feed needs to decide whether it covers it.
pub async fn held_instruments(pool: &PgPool) -> Result<Vec<InstrumentRef>, sqlx::Error> {
    // position.instrument_id is text holding the numeric instrument.id.
    let rows = sqlx::query_as::<_, (i64, Option<String>, Option<String>, Option<String>, Option<String>)>(
        "SELECT DISTINCT i.id, i.symbol, i.instrument_class, i.asset_class, i.venue \
         FROM position p \
         JOIN instrument i ON i.id::text = p.instrument_id \
         WHERE p.net_qty <> 0 AND i.status = 'ACTIVE'",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(id, symbol, instrument_class, asset_class, venue)| {
            Some(InstrumentRef { id, symbol: symbol?, instrument_class, asset_class, venue })
        })
        .collect())
}

/// The instrument of every open order: any status but the terminal ones
/// (`OrderStatus::is_terminal`: filled, canceled, rejected, expired).
pub async fn open_order_instruments(pool: &PgPool) -> Result<Vec<InstrumentRef>, sqlx::Error> {
    // order_state.instrument_id is text holding the numeric instrument.id.
    let rows = sqlx::query_as::<_, (i64, Option<String>, Option<String>, Option<String>, Option<String>)>(
        "SELECT DISTINCT i.id, i.symbol, i.instrument_class, i.asset_class, i.venue \
         FROM order_state o \
         JOIN instrument i ON i.id::text = o.instrument_id \
         WHERE o.status NOT IN ('filled', 'canceled', 'rejected', 'expired') AND i.status = 'ACTIVE'",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(id, symbol, instrument_class, asset_class, venue)| {
            Some(InstrumentRef { id, symbol: symbol?, instrument_class, asset_class, venue })
        })
        .collect())
}

/// The IBKR contracts of `ids` (`broker_instrument` rows of IBKR_TWS with a
/// conId), for the IBKR quote and close sources.
pub async fn ibkr_listings(pool: &PgPool, ids: &[i64]) -> Result<HashMap<i64, IbkrListing>, sqlx::Error> {
    let rows = sqlx::query_as::<_, (i64, String, Option<String>, Option<String>)>(
        "SELECT bi.instrument_id, bi.native_id, i.instrument_class, bi.broker_exchange \
         FROM broker_instrument bi \
         JOIN instrument i ON i.id = bi.instrument_id \
         WHERE bi.broker_code = 'IBKR_TWS' AND bi.native_id IS NOT NULL AND bi.instrument_id = ANY($1)",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(id, native, class, exchange)| Some((id, IbkrListing::from_row(&native, class.as_deref(), exchange.as_deref())?)))
        .collect())
}

/// [`ibkr_listings`] as the gateway's listings reader.
fn listings_reader(
    pool: PgPool,
) -> impl Fn(Vec<i64>) -> futures_util::future::BoxFuture<'static, Result<HashMap<i64, IbkrListing>, String>> + Clone + Send + Sync + 'static {
    move |ids| {
        let pool = pool.clone();
        Box::pin(async move { ibkr_listings(&pool, &ids).await.map_err(|e| e.to_string()) })
    }
}

/// What to tell the gateway, given what it was last told: (to subscribe, to unsubscribe).
pub fn diff(sent: &BTreeSet<i64>, held: &[InstrumentRef]) -> (Vec<InstrumentRef>, Vec<i64>) {
    let now: BTreeSet<i64> = held.iter().map(|i| i.id).collect();
    let subscribe = held.iter().filter(|i| !sent.contains(&i.id)).cloned().collect();
    let unsubscribe = sent.difference(&now).copied().collect();
    (subscribe, unsubscribe)
}

/// Tell the gateway `owner` now wants exactly `now` at `priority`, given what
/// it was last told (`sent`, kept up to date). The newly subscribed.
pub fn sync_owner(md: &MdHandle, owner: &str, priority: Priority, sent: &mut BTreeSet<i64>, now: &[InstrumentRef]) -> Vec<InstrumentRef> {
    let (subscribe, unsubscribe) = diff(sent, now);
    if !subscribe.is_empty() {
        info!(owner, count = subscribe.len(), "market data: subscribing instruments");
        sent.extend(subscribe.iter().map(|i| i.id));
        md.subscribe(owner, priority, subscribe.clone());
    }
    if !unsubscribe.is_empty() {
        info!(owner, count = unsubscribe.len(), "market data: unsubscribing instruments no longer wanted");
        for id in &unsubscribe {
            sent.remove(id);
        }
        md.unsubscribe(owner, &unsubscribe);
    }
    subscribe
}

/// Keep the gateway's subscriptions equal to the held set and the open
/// orders' listings, for the life of the process. A failed read keeps the
/// last set. The IBKR listings follow everything wanted (see
/// `ibkr_tws::feed::follow_listings`).
///
/// An instrument that newly enters the held set also gets its previous session's
/// close backfilled (in the background, so it never holds the subscription up).
pub async fn run(
    pool: PgPool,
    md: MdHandle,
    mut order_rx: broadcast::Receiver<OrderLaneEvent>,
    close_sources: CloseSources,
    policy: PolicyHandle,
) -> ! {
    // Whoever wants a listing (held, orders, strategies, viewers), the IBKR
    // feed needs its conId: follow the gateway's wanted set.
    let listings = gateway::connectors::ibkr_tws::feed::listings();
    let read = listings_reader(pool.clone());
    // A listing wanted before the next refresh (just opened in Trade) is read
    // on demand by the IBKR history and close sources.
    listings.set_reader(std::sync::Arc::new(read.clone()));
    tokio::spawn(gateway::connectors::ibkr_tws::feed::follow_listings(md.clone(), listings.clone(), read.clone()));
    let (mut held, mut orders) = (Vec::new(), Vec::new());
    let (mut sent_held, mut sent_orders) = (BTreeSet::new(), BTreeSet::new());
    loop {
        // A venue listed after boot (an import, a universe load) gets its
        // default source rows before anything on it is priced or shown.
        match crate::venue_sources::seed_new_venues(&pool, &policy).await {
            Ok(0) => {}
            Ok(n) => info!(rows = n, "market data: seeded source rows for new venues"),
            Err(e) => warn!(error = %e, "market data: could not seed new venues' sources"),
        }
        match held_instruments(&pool).await {
            Ok(h) => held = h,
            Err(e) => warn!(error = %e, "market data: could not read held instruments, keeping the last set"),
        }
        match open_order_instruments(&pool).await {
            Ok(o) => orders = o,
            Err(e) => warn!(error = %e, "market data: could not read open orders, keeping the last set"),
        }
        let new = sync_owner(&md, HELD, Priority::Held, &mut sent_held, &held);
        sync_owner(&md, ORDERS, Priority::Orders, &mut sent_orders, &orders);
        // The IBKR contracts of everything now wanted, before backfilling
        // closes: the IBKR close source looks a listing up by its conId.
        listings.refresh(&md, &read).await;
        if !new.is_empty() {
            tokio::spawn(crate::closes::backfill(
                pool.clone(),
                close_sources.clone(),
                policy.clone(),
                new.iter().map(|i| i.id).collect(),
                chrono::Utc::now(),
            ));
        }
        tokio::select! {
            _ = next_recheck(&mut order_rx) => {}
            _ = sleep(Duration::from_secs(IDLE_RECHECK_SECS)) => {}
        }
    }
}

/// What an order-lane receive means for a feed's held set.
#[derive(Debug, PartialEq)]
enum Recheck {
    Yes,
    Closed,
}

/// A position change means the held set may have changed; an order event
/// (one opened, filled, canceled, …) that the open orders may have. So does a
/// lag: the skipped events may have included one, and re-reading is cheap.
fn needs_recheck(r: &Result<OrderLaneEvent, broadcast::error::RecvError>) -> Recheck {
    match r {
        Ok(OrderLaneEvent::PositionChanged { .. } | OrderLaneEvent::Appended { .. }) => Recheck::Yes,
        Err(broadcast::error::RecvError::Lagged(_)) => Recheck::Yes,
        Err(broadcast::error::RecvError::Closed) => Recheck::Closed,
    }
}

/// Resolve on the next order-lane event that warrants a re-read. The lane only
/// closes when the bus is gone; never end the session over it — a feed with no
/// order lane still streams fine — so park instead.
///
/// Drains whatever is already queued before resolving: one re-read covers a
/// whole burst of fills, so a sweep of partials costs one query, not one each.
async fn next_recheck(order_rx: &mut broadcast::Receiver<OrderLaneEvent>) {
    loop {
        match needs_recheck(&order_rx.recv().await) {
            Recheck::Yes => {
                while !matches!(
                    order_rx.try_recv(),
                    Err(broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed)
                ) {}
                return;
            }
            Recheck::Closed => std::future::pending::<()>().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::broadcast::error::RecvError;
    use uuid::Uuid;

    #[test]
    fn position_changed_means_recheck() {
        let ev = OrderLaneEvent::PositionChanged { portfolio_id: Uuid::nil(), instrument_id: "1".into() };
        assert_eq!(needs_recheck(&Ok(ev)), Recheck::Yes);
    }

    /// An order event may open or close an order: the open orders are re-read.
    #[test]
    fn an_order_event_means_recheck() {
        let ev = OrderLaneEvent::Appended {
            order_id: Uuid::nil(),
            global_position: 1,
            event_type: "order_routed".into(),
        };
        assert_eq!(needs_recheck(&Ok(ev)), Recheck::Yes);
    }

    #[test]
    fn lagged_order_lane_means_recheck() {
        assert_eq!(needs_recheck(&Err(RecvError::Lagged(3))), Recheck::Yes);
    }

    /// A sweep of partial fills must cost one held-set re-read, not one per fill.
    #[tokio::test]
    async fn next_recheck_coalesces_a_burst() {
        let bus = crate::event_bus::EventBus::new();
        let mut rx = bus.subscribe_order();
        for _ in 0..3 {
            bus.publish_order(OrderLaneEvent::PositionChanged { portfolio_id: Uuid::nil(), instrument_id: "1".into() });
        }

        next_recheck(&mut rx).await;

        assert!(matches!(rx.try_recv(), Err(broadcast::error::TryRecvError::Empty)));
    }

    #[test]
    fn closed_order_lane_parks() {
        assert_eq!(needs_recheck(&Err(RecvError::Closed)), Recheck::Closed);
    }

    fn held(id: i64) -> InstrumentRef {
        InstrumentRef { id, symbol: format!("S{id}"), instrument_class: None, asset_class: None, venue: None }
    }

    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn ibkr_listings_read_the_con_id_and_exchange() {
        let url = std::env::var("OMS_TEST_DATABASE_URL").expect("set OMS_TEST_DATABASE_URL to a disposable database");
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .after_connect(|conn, _| {
                Box::pin(async move {
                    sqlx::query("SET search_path TO oms, public").execute(&mut *conn).await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .unwrap();
        let mut ids = Vec::new();
        for (class, native, exchange) in [("FUTURE", Some("495512563"), "CME"), ("SPOT", None, "NASDAQ")] {
            let symbol = format!("T{}", &Uuid::new_v4().simple().to_string()[..10]);
            let id: i64 = sqlx::query_scalar(
                "INSERT INTO instrument (symbol, venue, name, asset_class, instrument_class, currency, status, price_precision, price_increment) \
                 VALUES ($1, 'XCME', $1, 'EQUITY', $2, 'USD', 'ACTIVE', 2, 0.01) RETURNING id",
            )
            .bind(&symbol).bind(class).fetch_one(&pool).await.unwrap();
            sqlx::query("INSERT INTO broker_instrument (instrument_id, broker_code, broker_symbol, broker_exchange, native_id, is_tradeable) VALUES ($1, 'IBKR_TWS', $2, $3, $4, true)")
                .bind(id).bind(&symbol).bind(exchange).bind(native).execute(&pool).await.unwrap();
            ids.push(id);
        }
        let got = ibkr_listings(&pool, &ids).await.unwrap();
        for id in &ids {
            sqlx::query("DELETE FROM instrument WHERE id = $1").bind(id).execute(&pool).await.unwrap();
        }
        assert_eq!(got.len(), 1, "a row without a conId is no IBKR listing");
        let l = &got[&ids[0]];
        assert_eq!((l.con_id, l.exchange.as_str()), (495512563, "CME"));
    }

    /// Instruments of non-terminal orders are subscribed for the "orders"
    /// owner at `Priority::Orders`; once the order is terminal they are let go.
    #[tokio::test]
    #[ignore = "needs OMS_TEST_DATABASE_URL pointing at a disposable Postgres"]
    async fn open_orders_are_subscribed() {
        use dataprovider::Priority;
        let url = std::env::var("OMS_TEST_DATABASE_URL").expect("set OMS_TEST_DATABASE_URL to a disposable database");
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .after_connect(|conn, _| {
                Box::pin(async move {
                    sqlx::query("SET search_path TO oms, public").execute(&mut *conn).await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .unwrap();
        let (order_id, _, instrument) = crate::execution::tests::seeded_order(&pool, 0).await;
        let id: i64 = instrument.parse().unwrap();
        let (gw, _quotes) = gateway::md::MarketDataGateway::new(gateway::stream_health::StreamHealthRegistry::new());
        let md = gw.handle();
        let mut sent = BTreeSet::new();

        let open = open_order_instruments(&pool).await;
        sync_owner(&md, ORDERS, Priority::Orders, &mut sent, open.as_deref().unwrap_or_default());
        let while_open = md.priority(id);
        sqlx::query("UPDATE order_state SET status = 'filled' WHERE order_id = $1").bind(order_id).execute(&pool).await.unwrap();
        let done = open_order_instruments(&pool).await;
        sync_owner(&md, ORDERS, Priority::Orders, &mut sent, done.as_deref().unwrap_or_default());
        let after = md.priority(id);
        // before any assert, so a failing run cleans up too
        crate::execution::tests::remove_seeded(&pool, order_id).await;

        assert!(open.unwrap().iter().any(|i| i.id == id), "a submitted order's instrument is open");
        assert_eq!(while_open, Some(Priority::Orders));
        assert!(!done.unwrap().iter().any(|i| i.id == id), "a filled order is terminal");
        assert_eq!(after, None);
    }

    #[test]
    fn diff_subscribes_new_and_unsubscribes_gone() {
        let sent = BTreeSet::from([1, 2]);
        assert_eq!(diff(&sent, &[held(2), held(3)]), (vec![held(3)], vec![1]));
    }
}
