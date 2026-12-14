use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use arc_swap::ArcSwap;
use sqlx::PgPool;
use tokio::task::JoinHandle;

use gateway::adapter::BrokerRegistry;
use gateway::md::MarketDataGateway;
use crate::event_bus::EventBus;
use gateway::contract::EngineHandle;
use crate::marks::MarkStore;
use gateway::stream_health::StreamHealthRegistry;

/// Handles for the supervised feed tasks, by connection code.
/// A credential change stops one task and starts its replacement.
///
/// This type uses a `Mutex<HashMap<..>>`, not the `ArcSwap` of the broker registry.
/// Feeds are not on the order path, so the lock costs nothing.
/// It needs `insert` and `remove` on single entries. `ArcSwap` only replaces a whole snapshot.
///
/// `abort()` is acceptable for feeds. `stream_supervisor` treats a dropped stream as a disconnect and reconnects.
/// Losing an in-flight quote to an abort equals losing it to a network error.
/// The system already tolerates this by design.
/// This reasoning does not apply to broker sessions. FIX sessions are not covered here.
#[derive(Clone, Default)]
pub struct StreamRegistry {
    handles: Arc<Mutex<HashMap<String, JoinHandle<()>>>>,
}

impl StreamRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a new feed task under `code`. It does not stop a task already there.
    /// A caller that replaces a running feed must call `abort_and_remove` first (see `reload.rs`).
    /// Otherwise the old task keeps running unsupervised and double-subscribes.
    pub fn insert(&self, code: impl Into<String>, handle: JoinHandle<()>) {
        self.handles.lock().unwrap().insert(code.into(), handle);
    }

    /// Whether a task is registered under `code`.
    pub fn contains(&self, code: &str) -> bool {
        self.handles.lock().unwrap().contains_key(code)
    }

    /// Stops, joins and removes the task under `code`, if any.
    /// Returns whether a task was removed. Does nothing if no task is registered,
    /// for example on first boot.
    pub async fn abort_and_remove(&self, code: &str) -> bool {
        // Drop the map lock before waiting. abort() only schedules the cancel.
        // The join proves the old task has released its socket before the replacement starts.
        let handle = self.handles.lock().unwrap().remove(code);
        if let Some(handle) = handle {
            handle.abort();
            let _ = handle.await;
            true
        } else {
            false
        }
    }
}

/// Shared application state injected into every Axum handler via State<AppState>.
/// OIDC sign-in as boot found it. `discovery_ok` is true only when the
/// provider answered discovery and the client secret was present.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct OidcStatus {
    pub configured: bool,
    pub issuer: Option<String>,
    pub discovery_ok: bool,
    pub error: Option<String>,
    pub redirect_uri: Option<String>,
}

/// Kafka as boot found it: the settings and what the outbox bridge last did.
/// Stored whenever Kafka is configured, even if the producer failed to start.
#[derive(Clone)]
pub struct KafkaView {
    pub config: crate::kafka::KafkaConfig,
    pub status: crate::kafka_outbox::OutboxStatus,
}

#[derive(Clone)]
pub struct AppState {
    pool: PgPool,
    /// `[auth.local].require_mfa`: when false (the default) a local password
    /// sign-in satisfies the MFA gate unless the user has enrolled TOTP.
    pub require_mfa: bool,
    /// `[auth].enable_signup` / `default_user_role`.
    pub signup: crate::accounts::SignupPolicy,
    /// SHA-256 of this boot's host token (see `admin_bootstrap::write_host_token`);
    /// `None` when none was written. Only loopback peers may present it.
    pub host_token_hash: Option<String>,
    /// Cookie policy and TTLs for browser sessions.
    /// Boot derives it once from the OIDC public base URL, or the bind address if OIDC is off
    /// (see `sessions::cookie_policy`). `auth::authenticate` is its only reader.
    pub session_config: crate::sessions::SessionConfig,
    /// What boot learned about OIDC sign-in. Every clone shares it, so the admin console can say why sign-in is on or off.
    oidc_status: Arc<std::sync::RwLock<OidcStatus>>,
    /// Set once at boot, only when Kafka is configured.
    kafka: Arc<std::sync::OnceLock<KafkaView>>,
    /// Swappable, so a credential change publishes a new registry without a restart.
    /// Readers on the order path take an atomic load.
    /// An order already routing holds its own `Arc` and finishes with the adapter it started with.
    /// A `Mutex` here would put a lock on every order.
    registry: Arc<ArcSwap<BrokerRegistry>>,
    /// Serializes the whole reload, including store reads and stream joins.
    /// Order readers use `ArcSwap` and never take this lock.
    reload_lock: Arc<tokio::sync::Mutex<()>>,
    stream_health: StreamHealthRegistry,
    marks: MarkStore,
    /// Venue source policy the mark router ranks by; after saving `venue_source`
    /// rows call `venue_policy().reload(pool).await` to apply them live.
    venue_policy: crate::mark_router::PolicyHandle,
    /// Venue calendars for request-time pricing, reloaded every 10 minutes.
    calendars: crate::pricing::CalendarCache,
    /// Sources of official daily closes, by product; connectors register theirs here.
    close_sources: gateway::md::closes::CloseSources,
    /// Sources of bar history, by product; connectors register theirs here.
    bar_sources: gateway::md::bars::BarSources,
    /// Sources of contract lists (options chains, futures expiries), by product.
    contract_sources: gateway::md::contracts::ContractSources,
    /// Contract list loads running now (see `derivatives_api`).
    derivative_loads: crate::derivatives_api::Loads,
    /// How brokers trade contracts other providers listed, by broker code.
    contract_routes: gateway::routing::ContractRoutes,
    /// Bar history fetches in progress, so concurrent chart requests share one.
    bar_fetches: crate::bars::InFlight,
    /// Handles for Databento and Alpaca/Binance REST execution tasks. Public
    /// Binance/Bybit market-data feeds are never registered here.
    streams: StreamRegistry,
    /// The in-process event bus. A reload gives a restarted adapter or feed this same bus,
    /// not a copy that nothing reads.
    event_bus: EventBus,
    /// The order engine's inbox. A reload gives restarted connectors the engine that boot started.
    engine: EngineHandle,
    /// The market data gateway. A reload restarts a credentialed feed on the same gateway
    /// that the boot-time `mark_router` reads.
    market_data: Arc<MarketDataGateway>,
    /// The live 1m bar of each watched listing, built from the gateway's hub
    /// (spawned at boot, see `main`).
    live_bars: crate::live_bars::LiveBars,
    /// Market data owners held by open market stream sockets (`view:`/`watch:`).
    market_owners: crate::market_stream::Owners,
    /// Option IV sweeps: their status, one running at a time.
    vol_sweeps: crate::vol_sweep::Sweeps,
    /// The strategy registry as last loaded; admin writes reload it.
    strategies: crate::strategies::RegistrySnapshot,
    /// Strategies' FIX sessions (the acceptor, when configured).
    fix_sessions: crate::strategies::session::FixSessions,
}

impl AppState {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        pool: PgPool,
        registry: BrokerRegistry,
        stream_health: StreamHealthRegistry,
        event_bus: EventBus,
        engine: EngineHandle,
        market_data: Arc<MarketDataGateway>,
        session_config: crate::sessions::SessionConfig,
    ) -> Self {
        let marks = MarkStore::with_pokes(vec![event_bus.risk_poke().clone(), event_bus.stop_poke().clone()]);
        let venue_policy = crate::mark_router::PolicyHandle::new();
        let live_bars = crate::live_bars::LiveBars::new(market_data.live(), Some(pool.clone()), venue_policy.clone());
        let market_owners = crate::market_stream::Owners::new(market_data.handle(), crate::market_stream::VIEW_GRACE);
        Self {
            pool,
            require_mfa: false,
            signup: Default::default(),
            host_token_hash: None,
            session_config,
            oidc_status: Arc::new(std::sync::RwLock::new(OidcStatus::default())),
            kafka: Arc::new(std::sync::OnceLock::new()),
            registry: Arc::new(ArcSwap::from_pointee(registry)),
            reload_lock: Arc::new(tokio::sync::Mutex::new(())),
            stream_health,
            marks,
            venue_policy,
            calendars: crate::pricing::CalendarCache::default(),
            close_sources: gateway::md::closes::CloseSources::new(),
            bar_sources: gateway::md::bars::BarSources::new(),
            contract_sources: gateway::md::contracts::ContractSources::new(),
            derivative_loads: crate::derivatives_api::Loads::default(),
            contract_routes: gateway::routing::ContractRoutes::new(),
            bar_fetches: crate::bars::InFlight::default(),
            streams: StreamRegistry::new(),
            event_bus,
            engine,
            live_bars,
            market_owners,
            vol_sweeps: crate::vol_sweep::Sweeps::default(),
            market_data,
            strategies: crate::strategies::RegistrySnapshot::default(),
            fix_sessions: crate::strategies::session::FixSessions::default(),
        }
    }

    pub fn oidc_status(&self) -> OidcStatus {
        self.oidc_status.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn set_oidc_status(&self, status: OidcStatus) {
        *self.oidc_status.write().unwrap_or_else(|e| e.into_inner()) = status;
    }

    /// Only the first call has an effect.
    pub fn set_kafka(&self, view: KafkaView) {
        let _ = self.kafka.set(view);
    }

    pub fn kafka(&self) -> Option<&KafkaView> {
        self.kafka.get()
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// The live registry. The guard derefs to `BrokerRegistry`. Hold it only as long as needed.
    pub fn registry(&self) -> arc_swap::Guard<Arc<BrokerRegistry>> {
        self.registry.load()
    }

    /// Publishes a new registry. Readers see it on their next load.
    /// Code that already holds an adapter is unaffected.
    /// The `/admin/connections/reload` handler in `admin.rs` calls it.
    /// Boot calls it too (see `serve()`), so the first publish uses the same path.
    pub fn swap_registry(&self, registry: BrokerRegistry) {
        self.registry.store(Arc::new(registry));
    }

    pub async fn lock_reload(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.reload_lock.lock().await
    }


    pub fn stream_health(&self) -> &StreamHealthRegistry {
        &self.stream_health
    }

    pub fn marks(&self) -> &MarkStore { &self.marks }
    pub fn venue_policy(&self) -> &crate::mark_router::PolicyHandle { &self.venue_policy }

    pub fn calendars(&self) -> &crate::pricing::CalendarCache { &self.calendars }
    pub fn close_sources(&self) -> &gateway::md::closes::CloseSources { &self.close_sources }
    pub fn bar_sources(&self) -> &gateway::md::bars::BarSources { &self.bar_sources }
    pub fn contract_sources(&self) -> &gateway::md::contracts::ContractSources { &self.contract_sources }
    pub fn derivative_loads(&self) -> &crate::derivatives_api::Loads { &self.derivative_loads }
    pub fn contract_routes(&self) -> &gateway::routing::ContractRoutes { &self.contract_routes }
    pub fn bar_fetches(&self) -> &crate::bars::InFlight { &self.bar_fetches }

    pub fn streams(&self) -> &StreamRegistry {
        &self.streams
    }

    /// The process's one event bus. A clone is cheap and shares the same two lanes.
    pub fn event_bus(&self) -> &EventBus {
        &self.event_bus
    }

    pub fn engine(&self) -> &EngineHandle {
        &self.engine
    }

    /// The market data gateway, for starting feeds and telling it what is held.
    pub fn market_data(&self) -> &MarketDataGateway {
        &self.market_data
    }

    /// Live 1m bars of watched listings.
    pub fn live_bars(&self) -> &crate::live_bars::LiveBars {
        &self.live_bars
    }

    /// Owners held by market stream sockets.
    pub fn market_owners(&self) -> &crate::market_stream::Owners {
        &self.market_owners
    }

    pub fn vol_sweeps(&self) -> &crate::vol_sweep::Sweeps {
        &self.vol_sweeps
    }

    pub fn strategies(&self) -> &crate::strategies::RegistrySnapshot {
        &self.strategies
    }

    pub fn fix_sessions(&self) -> &crate::strategies::session::FixSessions {
        &self.fix_sessions
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gateway::connectors::alpaca::adapter::AlpacaAdapter;

    /// `PgPool::connect_lazy` builds a pool without ever connecting, so `AppState`
    /// can be constructed in a unit test without a real database.
    fn sample_state() -> AppState {
        let pool = PgPool::connect_lazy("postgres://localhost/oms_test_never_connects")
            .expect("connect_lazy never actually connects");
        let mut registry = BrokerRegistry::new();
        registry.register("ALPACA", "PAPER", sample_alpaca_adapter());
        // Nothing in these tests drains the quote channel — they only exercise
        // the registry swap and the stream registry, never a real quote.
        AppState::new(
            pool,
            registry,
            StreamHealthRegistry::new(),
            EventBus::new(),
            EngineHandle::new().0,
            Arc::new(MarketDataGateway::new(StreamHealthRegistry::new()).0),
            crate::sessions::SessionConfig {
                cookie_policy: crate::sessions::cookie_policy("localhost:3001", None),
                ttl: crate::sessions::SessionTtl::default(),
                public_base_url: None,
            },
        )
    }

    /// `AlpacaAdapter::new` just builds a `reqwest::Client` — no network I/O.
    fn sample_alpaca_adapter() -> Arc<AlpacaAdapter> {
        Arc::new(AlpacaAdapter::new(
            "key".to_string(),
            "secret".to_string(),
            "PAPER",
        ))
    }

    /// A reader that already resolved an adapter keeps working across a swap.
    /// This makes reload safe on the order path: an order in flight finishes with the adapter it started with.
    ///
    /// The test uses `#[tokio::test]` because `PgPool::connect_lazy` spawns a background task and needs a Tokio context.
    #[tokio::test]
    async fn a_held_adapter_survives_a_swap() {
        let state = sample_state();

        let before = state.registry();
        let had_alpaca = before.get("ALPACA", "PAPER").is_some();

        state.swap_registry(BrokerRegistry::new()); // empty: everything removed

        // The guard taken before the swap still sees the old registry.
        assert_eq!(before.get("ALPACA", "PAPER").is_some(), had_alpaca);
        // A guard taken after sees the new one.
        assert!(state.registry().get("ALPACA", "PAPER").is_none());
    }

    /// Two swaps in a row both land. A writer cannot publish a stale registry over a newer one.
    #[tokio::test]
    async fn the_last_swap_wins() {
        let state = sample_state();
        state.swap_registry(BrokerRegistry::new());
        let mut second = BrokerRegistry::new();
        second.register("ALPACA", "LIVE", sample_alpaca_adapter());
        state.swap_registry(second);
        assert!(state.registry().get("ALPACA", "LIVE").is_some());
    }

    /// Aborting a feed stops it. Re-inserting under the same code leaves no old task running.
    /// Two Databento sessions would double-subscribe and double-count marks.
    #[tokio::test]
    async fn replacing_a_stream_aborts_the_previous_one() {
        let reg = StreamRegistry::new();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<()>(1);

        let first = tokio::spawn(async move {
            // Hold the sender until aborted.
            let _tx = tx;
            std::future::pending::<()>().await;
        });
        reg.insert("databento-opra", first);

        assert!(reg.abort_and_remove("databento-opra").await);

        // The sender was dropped with the task, so the channel closes — this is
        // the actual proof the task was aborted, not just unregistered.
        assert_eq!(rx.try_recv(), Err(tokio::sync::mpsc::error::TryRecvError::Disconnected),
            "stop must finish cancellation before returning, not at a later await");
        // And the map entry itself is gone, not just the task inside it left
        // to dangle — reached via the private field directly (this test module
        // is a descendant of `app_state`, so it sees what `codes()` used to
        // expose) now that the diagnostics-only accessor is gone.
        assert!(reg.handles.lock().unwrap().is_empty(), "abort_and_remove must also remove the map entry");
        assert!(!reg.abort_and_remove("databento-opra").await);
    }
}
