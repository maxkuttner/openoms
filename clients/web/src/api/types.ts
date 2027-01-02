import type { FeeAmount } from "../fees";
// Hand-written mirror of the admin API resource shapes (src/admin.rs, src/handlers.rs).
// Could be generated from the OpenAPI doc later (openapi-typescript) to avoid drift.

export interface Portfolio {
  id: string;
  code: string;
  name: string;
  status: string;
  base_currency: string | null;
  created_at: string;
  updated_at: string;
}

export interface Account {
  id: string;
  code: string;
  broker_connection_code: string;
  external_account_ref: string;
  status: string;
  created_at: string;
  updated_at: string;
}

export interface StreamHealth {
  broker_code: string;
  environment: string;
  kind: "feed" | "execution";
  transport: "websocket" | "fix";
  /** connecting: an attempt is running; live: heartbeat fresh; down: failed, a
   *  retry is scheduled; stopped: no retry until credentials/config change. */
  state: "connecting" | "live" | "down" | "stopped";
  connected_since: string | null;
  /** Last order/fill event (a quote, for a feed); not the freshness signal. */
  last_event_at: string | null;
  last_error: string | null;
  /** Last time the stream verified it is alive or made an attempt. */
  last_checked_at: string | null;
  /** When the next attempt runs; set while down. */
  next_retry_at: string | null;
  /** Expected liveness interval; live without a check for 2× this reads down. */
  heartbeat_secs: number;
}

export interface BrokerConnection {
  code: string;
  broker_code: string;
  environment: string;
  status: string;
  created_at: string;
  updated_at: string;
}

// A configured feed connection row. Mirrors admin.rs's FeedConnectionSummary.
export interface FeedConnectionSummary {
  code: string;
  provider: string;
  dataset: string | null;
  status: string;
  created_at: string;
  updated_at: string;
}

// --- Credentials (src/admin.rs, src/credentials.rs) -----------------------
//
// Shared by broker-connections and feed-connections: GET/PUT/DELETE
// .../credentials and POST .../credentials/test all speak these shapes.

export interface RedactedField {
  name: string;
  /**
   * The stored value, when it is safe to echo and safe to submit back
   * unchanged. Null for both secrets and masked identifiers — in either case
   * the input must be left blank, so an untouched field submits empty and the
   * server's merge rule keeps what is stored.
   */
  value: string | null;
  secret: boolean;
  /** Display-only preview of a withheld value. Never send this back. */
  hint: string | null;
}

export interface RedactedCredentials {
  code: string;
  state: "configured" | "unconfigured" | "error";
  /** Populated only when state === "configured". */
  fields: RedactedField[];
  /** Set only when state === "error". */
  message: string | null;
  updated_at: string | null;
}

export interface TestResponse {
  tested: boolean;
  ok: boolean;
  message: string | null;
  /** Tested, not ok, yet saving is allowed: the venue is not ready (say, IB
   * Gateway not running yet). Absent when false. */
  warning?: boolean;
  /** Broker connections: the plan the test detected, if the connector can. */
  plan?: { id: string; label: string } | null;
  /** Why detection failed, when it did. */
  plan_error?: string | null;
}

// Serde external tagging on the Rust side (reload::ConnectionOutcome): unit
// variants serialize as bare strings, the one payload-carrying variant as an
// object — `{ Failed: "reason" }`.
export type ConnectionOutcome =
  | "Registered"
  | "Unconfigured"
  | "Disabled"
  | "RestartRequired"
  | { Failed: string };

export interface SaveResponse {
  redacted: RedactedCredentials;
  /** false for FIX (IbkrFix/BinanceFix) — never checked before writing. */
  tested: boolean;
  /** Why it was not tested, or what the test found (a pass with detail, or the warning). */
  message: string | null;
  /** The test found the venue not ready; saved anyway. Absent when false. */
  warning?: boolean;
  /** null only if the reload report unexpectedly lacked an entry for this code. */
  reload: ConnectionOutcome | null;
}

export interface ApiKeyRecord {
  id: string;
  principal_id: string;
  key_id: string;
  name: string | null;
  created_at: string;
  secret?: string; // returned once on creation
}

export interface Grant {
  id: string;
  principal_id: string;
  portfolio_id: string;
  can_trade: boolean;
  can_view: boolean;
  can_allocate: boolean;
  created_at: string;
  updated_at: string;
}

export interface RiskLimit {
  id: string;
  portfolio_id: string;
  instrument_id: string;
  trading_state: string;
  max_order_quantity: number | null;
  max_order_notional: number | null;
  max_position_quantity: number | null;
  max_position_notional: number | null;
  created_at: string;
  updated_at: string;
}


export interface BlotterRow {
  order_id: string;
  client_order_id: string;
  principal_id: string;
  principal_code: string;
  portfolio_id: string;
  portfolio_code: string;
  account_id: string;
  broker_connection_code: string;
  instrument_id: string;
  instrument_symbol: string | null;
  instrument_name: string | null;
  side: string;
  order_type: string;
  status: string;
  original_qty: number;
  leaves_qty: number;
  cum_qty: number;
  avg_px: number | null;
  /** The order's limit price; null for market orders. */
  limit_price: number | null;
  /** The trigger of a stop or stop-limit order; null otherwise. */
  stop_price: number | null;
  /** True if the order was placed as a synthetic stop. */
  synthetic: boolean;
  /** Why the order was canceled or expired, when known. */
  cancel_reason: string | null;
  fees: FeeAmount[];
  created_at: string;
  /** When the order was placed; the first sighting when `placed_is_first_seen`. */
  placed_at: string;
  placed_is_first_seen: boolean;
  /** Venue execution time; null when nothing has executed. */
  trade_time: string | null;
  /** When the OMS booked it. */
  booked_at: string;
  /** True when the venue sent no execution time and trade_time is the booking time. */
  trade_time_estimated: boolean;
  updated_at: string;
  /** True for a block order (it has an allocation plan). */
  is_block: boolean;
  /** Set on a leg of a futures roll: the roll's parent (spread) order. */
  parent_order_id?: string | null;
  /** `bracket` or `oco` on a member of such a group. */
  contingency?: string | null;
  /** Set on an algo parent: the algo's window, progress, price and slippage. */
  algo?: AlgoView | null;
}

/** One entry in an order's audit trail (GET /admin/orders/:id/events). */
export interface OrderEvent {
  version: number;
  event_id: string;
  event_type: string;
  actor: string;
  /** When the domain decided the event. */
  occurred_at: string;
  /** When the store appended it — later than `occurred_at` for broker-driven events. */
  recorded_at: string;
  /** When the store appended it (same instant as `recorded_at`). */
  booked_at: string;
  status_after: string | null;
  correlation_id: string | null;
  causation_id: string | null;
  schema_version: number;
  summary: string;
  payload: unknown;
}

/** The `algo` field of POST /orders/submit. */
export type AlgoRequest = {
  kind: "twap" | "vwap" | "pov";
  start_at?: string;
  end_at: string;
  slice_secs: number;
  participation?: number;
  complete_at_end: boolean;
};

/** The algo block of an order view (AlgoView in docs/openapi.json). */
export type AlgoView = {
  kind: string;
  state: string;
  start_at: string;
  end_at: string;
  slice_secs: number;
  complete_at_end: boolean;
  participation?: number | null;
  arrival_px: number;
  avg_px?: number | null;
  progress: number;
  filled_qty: number;
  working_qty: number;
  slices_sent: number;
  slippage_bps?: number | null;
  curve_source?: string | null;
  reason?: string | null;
};

export interface InstrumentSummary {
  id: number;
  symbol: string;
  name: string | null;
  venue: string;
  asset_class: string;
  status: string;
  /** Continuous dividend yield the option model uses (0.013 = 1.3 %). */
  dividend_yield: number;
}

/** One listed futures contract of a root (GET /futures/roots). */
export interface FutureContract {
  instrument_id: number;
  symbol: string;
  expiry_date: string;
  roll_date: string;
  contract_size: number;
}

/** GET /futures/roots. `front`/`next` are null when the root lists no such contract. */
export interface FutureRoot {
  code: string;
  name: string;
  venue: string;
  roll_warn_days: number;
  /** Price increment of the root's calendar spreads, i.e. a roll's limit price (ES: 0.05). */
  spread_tick: number;
  front: FutureContract | null;
  next: FutureContract | null;
}

/** GET /futures/roll-targets: a held futures position and the contract it rolls into. */
export interface RollTargetRow {
  portfolio_id: string;
  instrument_id: number;
  symbol: string;
  root: string;
  net_qty: number;
  roll_date: string;
  roll_warn_days: number;
  next: { instrument_id: number; symbol: string };
}

/** GET /alerts; `payload` is kind-specific (ROLL_DUE: see RollDuePayload). */
export interface AlertRow {
  id: string;
  kind: string;
  portfolio_id: string;
  instrument_id: number | null;
  payload: Record<string, unknown>;
  created_at: string;
}

/** POST /orders/roll */
export interface RollRequest {
  portfolio_id: string;
  from_instrument_id: number;
  to_instrument_id: number;
  qty: number;
  order_type: "market" | "limit";
  limit_price?: number;
  time_in_force: "day";
}
export interface RollIds {
  parent_order_id: string;
  child_order_ids: string[];
}

// --- Data sources per venue (src/venue_sources_api.rs) ---------------------

/** Can price right now: live or delayed. Everything else cannot. */
export type SourceStatus =
  | "live"
  | "delayed"
  | "down"
  | "stopped"
  | "off"
  | "not_set_up"
  | "not_subscribed"
  | "different_market";

/** One data product on one venue's row (GET /admin/venue-sources). */
export interface VenueProduct {
  /** BINANCE, BYBIT, OKX, COINBASE, IBKR_TWS, DATABENTO, ALPACA. */
  code: string;
  provider: string;
  label: string;
  kind: "own_feed" | "broker_relay" | "vendor" | "different_market";
  status: SourceStatus;
  /** Listings of the venue it can price; always 0 for different_market. */
  covers: number;
  /** 1 = used first; null = not in the venue's order yet. */
  rank: number | null;
  enabled: boolean;
  /** This OMS version has a source for it; false = listed only, cannot be used. */
  available: boolean;
  /** Why it is not live, or "no listings it can price" when covers is 0. */
  note: string | null;
  /** What the connections are entitled to for it (null = nothing known). */
  plan: { label: string; source: "detected" | "observed" | "manual"; checked_at: string } | null;
  /** The contract kinds it lists for this venue's derivatives markets (empty: none). */
  contracts: ("options" | "futures")[];
}

/** One venue's row on the Data feeds board. */
export interface VenueSources {
  venue: string;
  label: string;
  listings: number;
  listings_held: number;
  /** Every covering product is the venue's own feed. */
  exclusive: boolean;
  products: VenueProduct[];
  /** The derivatives markets on this venue (empty for a plain venue). */
  contract_markets: { kind: "options" | "futures"; label: string }[];
}

/** PUT /admin/venue-sources/{venue}: every product of the row exactly once. */
export interface SaveVenueSources {
  order: string[];
  disabled?: string[];
}

/** GET /admin/venue-sources/check?symbol=… */
export interface VenueCheck {
  listing: {
    instrument_id: number;
    symbol: string;
    name: string | null;
    venue: string;
    instrument_class: string | null;
    held: boolean;
  };
  winner: { code: string; label: string; status: SourceStatus } | null;
  backups: { code: string; label: string; status: SourceStatus }[];
  skipped: { code: string; label: string; reason: string }[];
  pricing: {
    price: number | null;
    step: "mid" | "last" | "close" | null;
    /** The session's last mark after the close (step "last"). */
    at_close: boolean;
    source: string | null;
    delayed: boolean;
    no_price_reason: string | null;
  } | null;
}

/** One currency of GET /portfolios/{id}/totals. Mark-dependent sums cover priced open positions only. */
export interface CurrencyTotals {
  currency: string;
  positions: number;
  /** Open (non-flat) positions. */
  open: number;
  unpriced: number;
  realized_pnl: number;
  unrealized_pnl: number;
  market_value: number;
  gross_exposure: number;
  day_pnl: number;
  /** Positions with no Day P&L (no price, or no previous close) left out of day_pnl. */
  day_pnl_missing: number;
}

/** The sums of GET /portfolios/{id}/totals in the base currency, from each row's converted amount. */
export interface BaseTotals {
  market_value: number;
  gross_exposure: number;
  unrealized_pnl: number;
  day_pnl: number;
  realized_pnl: number;
  /** Open positions left out of market value, gross exposure and unrealized (no price or no rate). */
  value_missing: number;
  /** Open positions left out of day_pnl. */
  day_pnl_missing: number;
  /** Rows left out of realized_pnl (no rate). */
  realized_missing: number;
  /** Rows with a value in a currency that has no rate into the base currency. */
  unconverted: number;
}

/** GET /portfolios/{id}/totals */
export interface PortfolioTotals {
  positions: number;
  unpriced: number;
  /** Null when the portfolio has no base currency: then there are no base totals. */
  base_currency: string | null;
  base: BaseTotals | null;
  /** In the order currencies first appear, each in its own amounts; never summed across currencies. */
  currencies: CurrencyTotals[];
}

/** One product's resolved entitlement on one venue. */
export interface ResolvedEntitlement {
  product: string;
  venue: string;
  level: "realtime" | "delayed" | "other_market" | "none";
  source: "detected" | "observed" | "manual";
  plan: string | null;
  reason: string;
  checked_at: string;
  /** Under a manual plan: the newest detected or observed evidence for the venue. */
  evidence: PlanEvidence | null;
}

/** What detection or a feed last said about one venue. */
export interface PlanEvidence {
  level: "realtime" | "delayed" | "other_market" | "none";
  source: "detected" | "observed";
  plan: string | null;
  reason: string;
  checked_at: string;
}

/** GET /admin/broker-connections/{code}/data-plan. */
export interface DataPlanView {
  /** "auto" or one of `plans`' ids. */
  setting: string;
  plans: { id: string; label: string }[];
  can_detect: boolean;
  resolved: ResolvedEntitlement[];
}

export type KillScope = "own" | "managed" | "all";

/** Answer of `POST /risk/kill`. */
export type KillReport = {
  cancelled: number;
  cancel_failures: string[];
  flatten_sent: number;
  flatten_failures: string[];
  halted_portfolios: string[];
  halted_principal: string | null;
  halted_strategies: string[];
};

/** Target of `POST /risk/resume`: exactly one is set. */
export type ResumeRequest = { portfolio_id?: string; principal_id?: string; all?: boolean };

export type RiskPortfolioState = { portfolio_id: string; code: string; state: string; state_scope: string | null };
export type RiskHalted = { principal_id: string; code: string; halted_at: string };
export type RiskEvent = {
  id: string;
  at: string;
  actor_principal_id: string | null;
  action: string;
  scope: string;
  portfolio_id: string | null;
  target_principal_id: string | null;
  flatten: boolean;
  cancelled: number;
  detail: string | null;
};

/** Answer of `GET /risk/status`. */
export type RiskStatusData = {
  portfolios: RiskPortfolioState[];
  halted_principals: RiskHalted[];
  events: RiskEvent[];
  /** Scopes the server lets this caller kill. */
  kill_scopes: KillScope[];
};

/** One order's stored TCA (OrderTca in docs/openapi.json). */
export type OrderTca = {
  order_id: string;
  portfolio_id: string;
  portfolio_code: string;
  strategy_code?: string | null;
  symbol: string;
  side: string;
  filled_qty: number;
  avg_px: number;
  notional: number;
  currency: string;
  arrival_px?: number | null;
  arrival_at?: string | null;
  vwap_px?: number | null;
  vwap_from: string;
  vwap_to: string;
  vwap_bars: number;
  /** Positive means the order paid more than the benchmark. */
  slippage_arrival_bps?: number | null;
  slippage_vwap_bps?: number | null;
  arrival_reason?: string | null;
  vwap_reason?: string | null;
  computed_at: string;
};

/** GET /orders/{id}/tca when there is no stored row. */
export type TcaPending = { status: "pending" | "not_measured"; reason?: string | null };

/** One line of the TCA summary (TcaRow in docs/openapi.json). */
export type TcaRow = {
  group?: string | null;
  currency: string;
  orders: number;
  measured_arrival: number;
  measured_vwap: number;
  arrival_bps?: number | null;
  vwap_bps?: number | null;
};

/** One instrument of a statement. A value with no stored close is null and `no_price_reason` says why. */
export type StatementLine = {
  instrument_id: string;
  symbol: string;
  currency: string;
  open_qty: number;
  open_avg_cost: number;
  open_close_px?: number | null;
  open_close_date?: string | null;
  open_close_kind?: string | null;
  close_qty: number;
  close_avg_cost: number;
  close_px?: number | null;
  close_date?: string | null;
  close_kind?: string | null;
  realized_pnl_day: number;
  unrealized_open?: number | null;
  unrealized_close?: number | null;
  total_pnl?: number | null;
  no_price_reason?: string | null;
};

export type StatementSummary = {
  currency: string;
  realized_pnl_day: number;
  total_pnl?: number | null;
  unpriced_lines: number;
  /** [fee currency, amount] pairs. */
  fees: [string, number][];
};

export type StatementTrade = {
  at: string;
  symbol: string;
  side: string;
  qty: number;
  price: number;
  currency: string;
  source: string;
  venue?: string | null;
  order_id?: string | null;
};

export type StatementFee = {
  at: string;
  symbol: string;
  amount: number;
  currency: string;
  effect: string;
  source: string;
  moves_pnl: boolean;
};

export type Statement = {
  portfolio_id: string;
  portfolio_code: string;
  date: string;
  from: string;
  to: string;
  generated_at: string;
  summary: StatementSummary[];
  positions: StatementLine[];
  trades: StatementTrade[];
  fees: StatementFee[];
};

/** A drop copy session (DropCopyRow in docs/openapi.json). */
export type DropCopyRow = {
  code: string;
  sender_comp_id: string;
  target_comp_id: string;
  /** Null: every portfolio. */
  portfolio_ids?: string[] | null;
  enabled: boolean;
  /** A logon is open now. */
  connected: boolean;
  /** Reports waiting to be sent. */
  queued: number;
  oldest_queued_at?: string | null;
};

export type CreateDropCopy = {
  code: string;
  sender_comp_id: string;
  target_comp_id: string;
  portfolio_ids?: string[];
};

export type UpdateDropCopy = {
  enabled?: boolean;
  /** Omit to keep; null for every portfolio. */
  portfolio_ids?: string[] | null;
};

export type DropCopyCreated = { session: DropCopyRow; password: string; sessions_logged_out: number };
export type DropCopyChanged = { session?: DropCopyRow | null; sessions_logged_out: number };
