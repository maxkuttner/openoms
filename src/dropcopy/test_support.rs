//! Test plumbing for the drop copy runtime: a QuickFIX initiator that plays
//! the downstream, and rows the tests own.

use std::sync::mpsc as std_mpsc;
use std::time::Duration;

use gateway::fix_acceptor::BEGIN_STRING;
use quickfix::{
    Application, ApplicationCallback, ConnectionHandler, Dictionary, FieldMap, FixSocketServerKind, Initiator, LogCallback,
    LogFactory, MemoryMessageStoreFactory, Message, MsgFromAppError, SessionId, SessionSettings,
};
use sqlx::PgPool;
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::app_state::AppState;
use crate::config::FixAcceptorSettings;
use crate::dropcopy::store::{self, DropCopy, DropCopyLogon};
use crate::strategies::test_support::{seed_account, user};

pub enum Seen {
    Logon,
    App(String),
}

struct Silent;

impl LogCallback for Silent {}

struct Client {
    password: String,
    seen: mpsc::UnboundedSender<Seen>,
}

impl ApplicationCallback for Client {
    fn on_logon(&self, _: &SessionId) {
        let _ = self.seen.send(Seen::Logon);
    }
    fn on_msg_to_admin(&self, msg: &mut Message, _: &SessionId) {
        if msg.with_header(|h| h.get_field(35)).as_deref() == Some("A") {
            let _ = msg.set_field(554, self.password.as_str());
        }
    }
    fn on_msg_from_app(&self, msg: &Message, _: &SessionId) -> Result<(), MsgFromAppError> {
        let _ = self.seen.send(Seen::App(msg.to_fix_string().unwrap_or_default()));
        Ok(())
    }
}

/// The downstream system: a FIX initiator on its own thread.
pub struct Downstream {
    comp_id: String,
    seen: mpsc::UnboundedReceiver<Seen>,
    stop: std_mpsc::Sender<()>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Downstream {
    pub fn connect(port: u16, comp_id: &str, password: &str) -> Self {
        let (tx, seen) = mpsc::unbounded_channel();
        let (stop, stopped) = std_mpsc::channel::<()>();
        let (comp, pw) = (comp_id.to_string(), password.to_string());
        let thread = std::thread::spawn(move || {
            let mut settings = SessionSettings::new();
            let mut d = Dictionary::new();
            d.set("ConnectionType", "initiator".to_string()).unwrap();
            d.set("SocketConnectHost", "127.0.0.1".to_string()).unwrap();
            d.set("SocketConnectPort", port as i32).unwrap();
            d.set("HeartBtInt", 30i32).unwrap();
            d.set("ReconnectInterval", 1i32).unwrap();
            d.set("StartTime", "00:00:00".to_string()).unwrap();
            d.set("EndTime", "00:00:00".to_string()).unwrap();
            d.set("UseDataDictionary", "N".to_string()).unwrap();
            d.set("ResetOnLogon", "Y".to_string()).unwrap();
            settings.set(None, d).unwrap();
            let sid = SessionId::try_new(BEGIN_STRING, &comp, "OMS", "").unwrap();
            let mut s = Dictionary::new();
            s.set("BeginString", BEGIN_STRING.to_string()).unwrap();
            s.set("SenderCompID", comp.clone()).unwrap();
            s.set("TargetCompID", "OMS".to_string()).unwrap();
            settings.set(Some(&sid), s).unwrap();
            let cb = Client { password: pw, seen: tx };
            let app = Application::try_new(&cb).unwrap();
            let store = MemoryMessageStoreFactory::new();
            let log = LogFactory::try_new(&Silent).unwrap();
            let mut init = Initiator::try_new(&settings, &app, &store, &log, FixSocketServerKind::SslSingleThreaded).unwrap();
            init.start().unwrap();
            let _ = stopped.recv();
            let _ = init.stop();
        });
        Self { comp_id: comp_id.to_string(), seen, stop, thread: Some(thread) }
    }

    /// Whether the logon went through within `secs`.
    pub async fn logged_on(&mut self, secs: u64) -> bool {
        let wait = async {
            while let Some(s) = self.seen.recv().await {
                if matches!(s, Seen::Logon) {
                    return true;
                }
            }
            false
        };
        tokio::time::timeout(Duration::from_secs(secs), wait).await.unwrap_or(false)
    }

    /// The next application message, as FIX text with `|` for SOH.
    pub async fn next_app(&mut self, secs: u64) -> Option<String> {
        let wait = async {
            while let Some(s) = self.seen.recv().await {
                if let Seen::App(m) = s {
                    return Some(m.replace('\u{1}', "|"));
                }
            }
            None
        };
        tokio::time::timeout(Duration::from_secs(secs), wait).await.unwrap_or(None)
    }

    /// Send an order as a downstream that should not.
    pub fn send_order(&self) {
        let text = "8=FIX.4.4|9=1|35=D|11=dc-order|55=BTCUSDT|100=BINANCE|54=1|38=1|40=2|44=100|59=1|10=000|";
        let msg = Message::try_from_text(&text.replace('|', "\u{1}")).unwrap();
        let sid = SessionId::try_new(BEGIN_STRING, &self.comp_id, "OMS", "").unwrap();
        quickfix::send_to_target(msg, &sid).unwrap();
    }

    /// Disconnect and free the session.
    pub fn stop(mut self) {
        let _ = self.stop.send(());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

pub fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// Start the acceptor of `state` on a free port with the sessions it holds.
pub fn start_acceptor(state: &AppState) -> u16 {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/crates/gateway/src/fix_acceptor/testdata");
    let port = free_port();
    let settings = FixAcceptorSettings { port, certificate: format!("{dir}/cert.pem"), private_key: format!("{dir}/key.pem") };
    state.fix_sessions().start(state, Some(settings)).expect("acceptor starts");
    port
}

/// A session of this test only: fresh CompIDs, the given portfolios (never
/// "every portfolio", which would queue other tests' orders). The password is "pw".
pub async fn session(pool: &PgPool, portfolios: &[Uuid], addresses: &[&str]) -> DropCopy {
    let c = format!("dc-{}", &Uuid::new_v4().simple().to_string()[..16]);
    let addresses: Vec<String> = addresses.iter().map(|a| a.to_string()).collect();
    store::create(pool, &c, &c, "OMS", "pw", &addresses, Some(portfolios)).await.unwrap()
}

/// Put exactly these sessions in the registry the acceptor reads: not the
/// whole table, so tests running side by side keep to their own CompIDs.
pub async fn serve(state: &AppState, pool: &PgPool, sessions: &[&DropCopy]) {
    let mut rows = Vec::new();
    for d in sessions {
        let hash: String = sqlx::query_scalar("SELECT password_hash FROM drop_copy WHERE code = $1").bind(&d.code).fetch_one(pool).await.unwrap();
        rows.push(DropCopyLogon {
            code: d.code.clone(),
            sender_comp_id: d.sender_comp_id.clone(),
            target_comp_id: d.target_comp_id.clone(),
            password_hash: hash,
            allowed_addresses: d.allowed_addresses.clone(),
            enabled: d.enabled,
        });
    }
    state.strategies().replace_drop_copies(rows);
}

/// An order of `portfolio` with an account; returns its id.
pub async fn order(pool: &PgPool, portfolio: Uuid, origin: &str) -> Uuid {
    let owner = user(pool, "trader", "ACTIVE").await;
    let account = seed_account(pool, portfolio).await;
    let connection: String = sqlx::query_scalar("SELECT broker_connection_code FROM account WHERE id = $1").bind(account).fetch_one(pool).await.unwrap();
    let (_, instrument) = crate::strategies::test_support::seed_pair(pool, &[&connection]).await;
    let id = Uuid::new_v4();
    let fix = (origin == "FIX").then(|| format!("fix-{}", &id.simple().to_string()[..8]));
    sqlx::query(
        "INSERT INTO order_state (order_id, client_order_id, principal_id, portfolio_id, account_id, broker_connection_code, \
            instrument_id, side, order_type, time_in_force, limit_price, original_qty, leaves_qty, cum_qty, avg_px, status, version, origin, fix_cl_ord_id) \
         VALUES ($1, $2, $3, $4, $5, $6, $9, 'buy', 'limit', 'gtc', 1, 3, 0, 3, 11, 'filled', 0, $7, $8)",
    )
    .bind(id)
    .bind(format!("api-{}", &id.simple().to_string()[..8]))
    .bind(owner)
    .bind(portfolio)
    .bind(account)
    .bind(connection)
    .bind(origin)
    .bind(fix)
    .bind(instrument.to_string())
    .execute(pool)
    .await
    .unwrap();
    id
}

/// Append an event; the trigger queues it. Returns its global position.
pub async fn event(pool: &PgPool, order: Uuid, version: i64, kind: &str, payload: serde_json::Value) -> i64 {
    sqlx::query_scalar("INSERT INTO order_event (order_id, version, event_id, event_type, payload_json) VALUES ($1, $2, $3, $4, $5) RETURNING global_position")
        .bind(order)
        .bind(version)
        .bind(Uuid::new_v4())
        .bind(kind)
        .bind(payload)
        .fetch_one(pool)
        .await
        .unwrap()
}

pub async fn queued(pool: &PgPool, code: &str) -> Vec<i64> {
    sqlx::query_scalar("SELECT global_position FROM drop_copy_queue WHERE drop_copy_code = $1 ORDER BY global_position")
        .bind(code)
        .fetch_all(pool)
        .await
        .unwrap()
}

pub fn fill(exec: &str, qty: f64, px: f64, cum: f64, leaves: f64, avg: f64) -> serde_json::Value {
    serde_json::json!({ "execution_id": exec, "fill_qty": qty, "fill_price": px, "cum_qty": cum, "leaves_qty": leaves, "avg_px": avg })
}
