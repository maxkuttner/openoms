// Fake OMS API for the landing-page demo recording.
//
// EVERYTHING HERE IS MADE UP: tickers, company names, prices, positions,
// orders, accounts. Nothing comes from a venue or a real data feed.
//
// Usage:
//   const ctx = await installMock(page);     // before page.goto(...)
//   await fillOrder(ctx);                    // after the UI submitted an order
//
// The mock covers three channels:
//   * REST         page.route("/api/**")        -> `fixtures` (+ mutable `ctx.state`)
//   * /api/updates page.routeWebSocket          -> "notices" that make the app refetch
//   * /api/market/stream                        -> status / book / trades / bar / quotes frames
//
// Time: the page clock is moved to a recent weekday at 11:20 New York time (market
// open, so the options chain says "Live", not "Closed"). Pass `{ at: Date }` to pick
// another instant, or `{ at: null }` to use the real clock.

// ---------------------------------------------------------------- helpers

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const r2 = (n) => Math.round(n * 100) / 100;
const r4 = (n) => Math.round(n * 10000) / 10000;
const uuid = () => crypto.randomUUID();

function hash(n) {
  let h = (n | 0) ^ 0x9e3779b9;
  h = Math.imul(h ^ (h >>> 15), 0x85ebca6b);
  h = Math.imul(h ^ (h >>> 13), 0xc2b2ae35);
  return ((h ^ (h >>> 16)) >>> 0) / 4294967296; // 0..1
}

/** Most recent weekday at 11:20 New York time, as a Date (DST-safe). */
export function lastMarketMorning(from = new Date()) {
  const ny = new Intl.DateTimeFormat("en-CA", { timeZone: "America/New_York", year: "numeric", month: "2-digit", day: "2-digit", weekday: "short" });
  for (let back = 0; back < 8; back++) {
    const probe = new Date(from.getTime() - back * 86400000);
    const p = Object.fromEntries(ny.formatToParts(probe).map((x) => [x.type, x.value]));
    if (p.weekday === "Sat" || p.weekday === "Sun") continue;
    // 11:20 NY = 16:20 UTC (EST) or 15:20 UTC (EDT); pick the one that maps back to 11:20.
    for (const utcHour of [16, 15]) {
      const d = new Date(`${p.year}-${p.month}-${p.day}T${String(utcHour).padStart(2, "0")}:20:00Z`);
      const h = new Intl.DateTimeFormat("en-US", { timeZone: "America/New_York", hour: "numeric", hourCycle: "h23" }).format(d);
      if (Number(h) === 11 && d <= from) return d;
      if (Number(h) === 11 && back > 0) return d;
    }
  }
  return from;
}

// ---------------------------------------------------------------- the made-up market

// px = price at demo start, prev = previous close. All fictional.
export const INSTRUMENTS = [
  { id: 1001, symbol: "ANT", name: "Antlia Corp", venue: "NASDAQ", asset_class: "equity", instrument_class: "stock", status: "active", has_options: true, px: 184.3, prev: 182.1, vol: 0.30 },
  { id: 1002, symbol: "VEGA", name: "Vega Dynamics", venue: "NYSE", asset_class: "equity", instrument_class: "stock", status: "active", has_options: false, px: 96.4, prev: 97.05, vol: 0.34 },
  { id: 1003, symbol: "ORN", name: "Orion Labs", venue: "NASDAQ", asset_class: "equity", instrument_class: "stock", status: "active", has_options: false, px: 412.75, prev: 408.2, vol: 0.28 },
  { id: 1004, symbol: "LYRA", name: "Lyra Semiconductor", venue: "NASDAQ", asset_class: "equity", instrument_class: "stock", status: "active", has_options: false, px: 58.9, prev: 58.2, vol: 0.45 },
  { id: 1005, symbol: "BTCUSDT", name: "Bitcoin / Tether", venue: "BINANCE", asset_class: "crypto", instrument_class: "spot", status: "active", has_options: false, px: 61240, prev: 60180, vol: 0.55 },
  { id: 1006, symbol: "ETHUSDT", name: "Ether / Tether", venue: "BINANCE", asset_class: "crypto", instrument_class: "spot", status: "active", has_options: false, px: 3120.4, prev: 3151.9, vol: 0.6 },
];
const byId = (id) => INSTRUMENTS.find((i) => i.id === Number(id));
const sourceOf = (id) => (byId(id)?.venue === "BINANCE" ? "BINANCE" : "ALPACA");

// Strikes run 100..300 in steps of 5; option ids are 200000 + expiryIdx*1000 + strikeIdx*2 + (put ? 1 : 0).
const OPT_BASE = 200000;
const strikeOf = (sIdx) => 100 + sIdx * 5;
const N_STRIKES = 41;

const T_ZERO_REAL = Date.now();
// A slow, deterministic wiggle: the same function feeds bars, the book and marks, so the
// chart's last bar, the header price and the ladder agree and drift gently while recording.
function rawPath(id, tSec) {
  const k = id % 97;
  const noise = hash(Math.floor(tSec / 60) * 131 + id) - 0.5; // per-minute jitter
  return 1 + 0.045 * Math.sin(tSec / 270000 + k) + 0.02 * Math.sin(tSec / 61000 + k * 2) + 0.007 * Math.sin(tSec / 7300 + k * 3)
    + 0.0035 * Math.sin(tSec / 1150 + k) + 0.0012 * noise;
}

// ---------------------------------------------------------------- context / state

export const PORTFOLIO_ID = "5b1c0a52-7d5e-4a39-9a58-0d1f3c1a9a01";
const ACCOUNT_ID = "9f2d7c10-35be-4a0e-8d11-6d2f0c5e7a02";
const BINANCE_ACCOUNT_ID = "3c8e1f44-0b6a-4d2e-9a7f-5e1d2c3b4a05";

function makeCtx(startVirtual) {
  const offset = startVirtual ? startVirtual.getTime() - Date.now() : 0;
  const ctx = {
    seen: new Set(),
    updates: new Set(), // open /api/updates sockets
    streams: new Set(), // open market streams: { ws, id, watched: number[] }
    offset,
    /** Virtual "now" in ms. */
    now: () => Date.now() + offset,
    state: { orders: [], positions: [], lastSubmitted: null, events: new Map() },
    log: false,
  };
  const t0 = ctx.now();
  // path anchored so that the price at demo start equals INSTRUMENTS[].px
  ctx.anchor = new Map(INSTRUMENTS.map((i) => [i.id, i.px / rawPath(i.id, t0 / 1000)]));
  ctx.price = (id, tMs = ctx.now()) => {
    const i = byId(id);
    return i ? i.px * (rawPath(i.id, tMs / 1000) / rawPath(i.id, t0 / 1000)) : 0;
  };
  ctx.expiries = makeExpiries(ctx.now());
  seedState(ctx);
  return ctx;
}

const iso = (ms) => new Date(ms).toISOString();
const nyDate = (ms) => new Intl.DateTimeFormat("en-CA", { timeZone: "America/New_York" }).format(new Date(ms));

function makeExpiries(nowMs) {
  const out = new Set();
  const today = nyDate(nowMs);
  const base = Date.UTC(+today.slice(0, 4), +today.slice(5, 7) - 1, +today.slice(8, 10));
  const day = 86400000;
  for (let d = 1; d < 70; d++) {
    const t = new Date(base + d * day);
    const dow = t.getUTCDay();
    if (dow === 5 && d < 49) out.add(t.toISOString().slice(0, 10)); // weeklies, 7 weeks
  }
  for (let m = 0; m < 9; m++) { // monthlies: third Friday
    const first = new Date(Date.UTC(+today.slice(0, 4), +today.slice(5, 7) - 1 + m, 1));
    const offs = (5 - first.getUTCDay() + 7) % 7;
    const third = new Date(first.getTime() + (offs + 14) * day).toISOString().slice(0, 10);
    if (third > today) out.add(third);
  }
  return [...out].sort().slice(0, 12);
}

// ---------------------------------------------------------------- options pricing (Black-Scholes, made-up vol)

const cnd = (x) => {
  const t = 1 / (1 + 0.2316419 * Math.abs(x));
  const d = 0.3989423 * Math.exp((-x * x) / 2);
  const p = d * t * (0.3193815 + t * (-0.3565638 + t * (1.781478 + t * (-1.821256 + t * 1.330274))));
  return x > 0 ? 1 - p : p;
};
function bs(S, K, T, sigma, call) {
  const r = 0.04;
  if (T <= 0) return Math.max(call ? S - K : K - S, 0);
  const d1 = (Math.log(S / K) + (r + (sigma * sigma) / 2) * T) / (sigma * Math.sqrt(T));
  const d2 = d1 - sigma * Math.sqrt(T);
  return call ? S * cnd(d1) - K * Math.exp(-r * T) * cnd(d2) : K * Math.exp(-r * T) * cnd(-d2) - S * cnd(-d1);
}

/** The made-up volatility: lower strikes a bit richer, short expiries a bit cheaper. */
function volOf(S, K, T) {
  const skew = 1 + Math.max(0, (S - K) / S) * 0.8;
  return 0.3 * skew * (1 - 0.12 * Math.exp(-T * 5));
}

/** What a sweep stores: per expiry, the strikes nearest 80, 85, … 120 % of the spot, out-of-the-money side. */
function sweptPoints(ctx) {
  const S = ctx.price(1001);
  const at = new Date(ctx.now()).toISOString();
  const all = Array.from({ length: N_STRIKES }, (_, s) => strikeOf(s));
  const nearest = (k) => all.reduce((a, b) => (Math.abs(b - k) < Math.abs(a - k) ? b : a));
  const strikes = [...new Set([0.8, 0.85, 0.9, 0.95, 1, 1.05, 1.1, 1.15, 1.2].map((m) => nearest(m * S)))];
  const atm = nearest(S);
  return ctx.expiries.flatMap((expiry, eIdx) => {
    const expires_at = `${expiry}T21:00:00Z`;
    const T = Math.max((Date.parse(expires_at) - ctx.now()) / (365.25 * 86400000), 0.0005);
    return strikes.flatMap((K) => {
      const sides = K === atm ? [false, true] : [K > S];
      return sides.map((call) => ({
        instrument_id: OPT_BASE + eIdx * 1000 + ((K - 100) / 5) * 2 + (call ? 0 : 1),
        expiry, expires_at, strike: K, kind: call ? "CALL" : "PUT", iv: volOf(S, K, T), from: "mid",
        spot: S, delayed: false, observed_at: at,
      }));
    });
  });
}

function decodeOption(ctx, id) {
  const n = Number(id) - OPT_BASE;
  if (n < 0) return null;
  const eIdx = Math.floor(n / 1000);
  const rest = n % 1000;
  const sIdx = Math.floor(rest / 2);
  const expiry = ctx.expiries[eIdx];
  if (!expiry || sIdx >= N_STRIKES) return null;
  return { eIdx, expiry, strike: strikeOf(sIdx), call: rest % 2 === 0 };
}
const optionSymbol = (root, expiry, strike, call) =>
  `${root}${expiry.slice(2, 4)}${expiry.slice(5, 7)}${expiry.slice(8, 10)}${call ? "C" : "P"}${String(strike * 1000).padStart(8, "0")}`;
const optionName = (expiry, strike, call) => {
  const d = new Date(`${expiry}T12:00:00Z`);
  const mon = d.toLocaleString("en-US", { month: "short", timeZone: "UTC" });
  return `ANT ${mon} ${d.getUTCDate()} '${expiry.slice(2, 4)} ${strike} ${call ? "Call" : "Put"}`;
};

/** { bid, ask, mid, last } of any instrument id (underlying, crypto or option). */
function quoteOf(ctx, id) {
  const opt = decodeOption(ctx, id);
  if (opt) {
    const S = ctx.price(1001);
    const expiryMs = Date.parse(`${opt.expiry}T21:00:00Z`);
    const T = Math.max((expiryMs - ctx.now()) / (365.25 * 86400000), 0.0005);
    const mid = Math.max(bs(S, opt.strike, T, volOf(S, opt.strike, T), opt.call), 0.02);
    const spread = Math.max(0.02, mid * 0.025);
    const bid = Math.max(0.01, r2(mid - spread / 2));
    const ask = r2(Math.max(bid + 0.01, mid + spread / 2));
    return { bid, ask, mid: r2((bid + ask) / 2), last: r2(mid * (1 + (hash(id + Math.floor(ctx.now() / 4000)) - 0.5) * 0.01)) };
  }
  const i = byId(id);
  const p = ctx.price(id);
  const tick = p < 5000 ? 0.01 : 0.1;
  const bid = Math.floor((p - p * 0.00006) / tick) * tick;
  const ask = bid + tick * Math.max(1, Math.round((p * 0.00012) / tick));
  return { bid: r4(bid), ask: r4(ask), mid: r4(p), last: r4(p), tick, i };
}

// ---------------------------------------------------------------- risk limits and the order event log

/** GLOBAL-MACRO's limits: the clip's second order goes over the gross exposure one. */
const RISK = { max_daily_loss: 25000, max_gross_exposure: 750000, max_net_exposure: 600000, max_open_orders: 50 };

const venueOf = (o) => (o.broker_connection_code === "binance-testnet" ? "BINANCE" : "ALPACA");
const submittedSummary = (o) =>
  `submitted ${o.side} ${o.original_qty} ${o.instrument_id} ${o.limit_price != null ? `${o.order_type} ${o.limit_price}` : o.order_type} (day)`;

/** Append one event to an order's timeline, shaped like GET /orders/:id/events. */
function logEvent(ctx, o, type, status, summary, atMs = ctx.now()) {
  const list = ctx.state.events.get(o.order_id) ?? [];
  ctx.state.events.set(o.order_id, list);
  list.push({
    version: list.length + 1, event_id: uuid(), event_type: type, actor: type === "order_submitted" ? "demo" : venueOf(o).toLowerCase(),
    occurred_at: iso(atMs), recorded_at: iso(atMs + 40), booked_at: iso(atMs + 40), status_after: status,
    correlation_id: o.order_id, causation_id: null, schema_version: 1, summary, payload: { status },
  });
}

// ---------------------------------------------------------------- seed data

const PAST = [
  // [minutesAgo, instrumentId, side, qty, type, limit, avg]
  [196, 1003, "buy", 100, "limit", 409.4, 409.38],
  [171, 1001, "buy", 400, "market", null, 181.85],
  [144, 1002, "sell", 250, "limit", 97.6, 97.62],
  [96, 1005, "buy", 0.25, "market", null, 60920],
  [58, 1006, "sell", 3, "limit", 3155, 3155.2],
  [37, 1001, "buy", 200, "limit", 183.5, 183.46],
];

function seedState(ctx) {
  const now = ctx.now();
  const S = ctx.state;
  S.positions = [
    { iid: 1001, qty: 1200, avg: 171.4, realized: 3180.5 },
    { iid: 1002, qty: -600, avg: 101.2, realized: 1240.0 },
    { iid: 1003, qty: 350, avg: 389.1, realized: 0 },
    { iid: 1005, qty: 1.25, avg: 54800, realized: 5412.75 },
    { iid: 1006, qty: 14, avg: 2890, realized: -312.4 },
  ];
  PAST.forEach(([ago, iid, side, qty, type, limit, avg], n) => {
    const t = now - ago * 60000;
    const o = baseOrder(ctx, { order_id: uuid(), iid, side, qty, type, limit, tMs: t });
    Object.assign(o, {
      status: "filled", cum_qty: qty, leaves_qty: 0, avg_px: avg,
      trade_time: iso(t + 1800 + n * 90), booked_at: iso(t + 2100),
      fees: [{ currency: byId(iid).asset_class === "crypto" ? "USD" : "USD", amount: r2(Math.max(1, Math.abs(qty) * avg * 0.00008)) }],
      updated_at: iso(t + 2400),
    });
    S.orders.push(o);
    logEvent(ctx, o, "order_submitted", "submitted", submittedSummary(o), t);
    logEvent(ctx, o, "order_routed", "routed", `routed to ${venueOf(o)} as ${o.order_id.slice(0, 8)}`, t + 900);
    logEvent(ctx, o, "order_filled", "filled", `filled ${qty} @ ${avg} on ${venueOf(o)} (${qty} cumulative, avg ${avg})`, t + 1800 + n * 90);
  });
  // one order still working at the venue
  const w = baseOrder(ctx, { order_id: uuid(), iid: 1004, side: "buy", qty: 500, type: "limit", limit: 57.9, tMs: now - 12 * 60000 });
  Object.assign(w, { status: "routed", updated_at: iso(now - 12 * 60000 + 900) });
  S.orders.push(w);
  logEvent(ctx, w, "order_submitted", "submitted", submittedSummary(w), now - 12 * 60000);
  logEvent(ctx, w, "order_routed", "routed", `routed to ${venueOf(w)} as ${w.order_id.slice(0, 8)}`, now - 12 * 60000 + 900);
}

function baseOrder(ctx, { order_id, iid, side, qty, type, limit, tMs, tif }) {
  const i = byId(iid);
  const opt = decodeOption(ctx, iid);
  const symbol = i ? i.symbol : opt ? optionSymbol("ANT", opt.expiry, opt.strike, opt.call) : String(iid);
  const name = i ? i.name : opt ? optionName(opt.expiry, opt.strike, opt.call) : null;
  return {
    order_id, client_order_id: order_id, principal_id: "u-1", principal_code: "demo",
    portfolio_id: PORTFOLIO_ID, portfolio_code: "GLOBAL-MACRO", account_id: ACCOUNT_ID, broker_connection_code: i?.asset_class === "crypto" ? "binance-testnet" : "alpaca-paper",
    instrument_id: String(iid), instrument_symbol: symbol, instrument_name: name,
    side, order_type: type, status: "submitted", original_qty: qty, leaves_qty: qty, cum_qty: 0, avg_px: null,
    limit_price: type === "limit" ? limit : null, stop_price: null, synthetic: false, cancel_reason: null, fees: [],
    created_at: iso(tMs), placed_at: iso(tMs), placed_is_first_seen: false, trade_time: null,
    booked_at: iso(tMs), trade_time_estimated: false, updated_at: iso(tMs), is_block: false, parent_order_id: null, contingency: null, algo: null,
  };
}

// ---------------------------------------------------------------- REST fixtures

/** The signed-in user (Demo Trader) and the one tradeable portfolio. */
const me = {
  auth_method: "password", role: "admin", principal_id: "u-1", code: "demo", display_name: "Demo Trader",
  must_change_password: false, totp_enrolled: true,
  portfolios: [{ portfolio_id: PORTFOLIO_ID, code: "GLOBAL-MACRO", name: "Global Macro", status: "ACTIVE", base_currency: "USD", can_trade: true, can_view: true, can_allocate: false }],
  can_approve: true, grants: [],
};

function positionRows(ctx) {
  return ctx.state.positions.filter((p) => p.qty !== 0).map((p) => {
    const i = byId(p.iid);
    const opt = decodeOption(ctx, p.iid);
    const q = quoteOf(ctx, p.iid);
    const mark = r2(q.mid);
    const mult = opt ? 100 : 1;
    const prev = i ? i.prev : null;
    const mv = r2(p.qty * mark * mult);
    return {
      portfolio_id: PORTFOLIO_ID, instrument_id: String(p.iid),
      instrument_symbol: i ? i.symbol : optionSymbol("ANT", opt.expiry, opt.strike, opt.call),
      instrument_name: i ? i.name : optionName(opt.expiry, opt.strike, opt.call),
      currency: "USD", net_qty: p.qty, avg_cost: r2(p.avg), realized_pnl: usd(r2(p.realized)), updated_at: iso(ctx.now()),
      mark, market_value: usd(mv), unrealized_pnl: usd(r2(p.qty * (mark - p.avg) * mult)), mark_ts: iso(ctx.now()), other_fees: [],
      mark_step: "mid", mark_source: sourceOf(p.iid), mark_delayed: false, mark_close_date: null, mark_at_close: false, no_price_reason: null,
      prev_close: prev, day_pnl: prev === null ? null : usd(r2(p.qty * (mark - prev) * mult)),
    };
  });
}

// Money as the API sends it: the demo book is all USD with a USD base, so the
// base amount is the amount at rate 1.
const usd = (amount) => ({ amount, currency: "USD", base: { amount, currency: "USD", rate: 1, rate_as_of: null, rate_source: null } });

function totals(ctx) {
  const rows = positionRows(ctx);
  const sum = (f) => r2(rows.reduce((s, r) => s + (f(r)?.amount ?? 0), 0));
  const gross = r2(rows.reduce((s, r) => s + Math.abs(r.market_value.amount), 0));
  const dayMissing = rows.filter((r) => r.day_pnl === null).length;
  const figures = {
    realized_pnl: sum((r) => r.realized_pnl), unrealized_pnl: sum((r) => r.unrealized_pnl), market_value: sum((r) => r.market_value),
    gross_exposure: gross, day_pnl: sum((r) => r.day_pnl),
  };
  return {
    positions: rows.length, unpriced: 0, base_currency: "USD",
    base: { ...figures, value_missing: 0, day_pnl_missing: dayMissing, realized_missing: 0, unconverted: 0 },
    currencies: [{ currency: "USD", positions: rows.length, open: rows.length, unpriced: 0, ...figures, day_pnl_missing: dayMissing }],
  };
}

function markRow(ctx, id) {
  const i = byId(id);
  const q = quoteOf(ctx, id);
  if (!i && !decodeOption(ctx, id)) return null;
  return {
    instrument_id: Number(id), bid: q.bid, ask: q.ask, mid: q.mid, prev_close: i ? i.prev : null,
    pct_change: i ? r2(((q.mid - i.prev) / i.prev) * 100) : null,
    price: q.mid, step: "mid", at_close: false, source: sourceOf(id), delayed: false, as_of: iso(ctx.now()), close_date: null, no_price_reason: null,
  };
}

const VENUE_ALPACA = {
  broker_code: "ALPACA", environment: "PAPER", broker_connection_code: "alpaca-paper", account_id: ACCOUNT_ID, eligible: true, reason: null,
  native_order_types: ["market", "limit", "stop", "stop_limit", "trailing_stop"], native_contingencies: ["bracket", "oco"], order_flags: [],
};
const VENUE_BINANCE = {
  broker_code: "BINANCE", environment: "TESTNET", broker_connection_code: "binance-testnet", account_id: BINANCE_ACCOUNT_ID, eligible: true, reason: null,
  native_order_types: ["market", "limit", "stop_limit"], native_contingencies: ["oco"], order_flags: [],
};
const venueOptions = (ctx, iid) => {
  const i = byId(iid);
  const nope = (v) => ({ ...v, eligible: false, account_id: null, reason: `does not list ${i?.symbol ?? "this instrument"}` });
  return i?.asset_class === "crypto" ? [nope(VENUE_ALPACA), VENUE_BINANCE] : [VENUE_ALPACA, nope(VENUE_BINANCE)];
};

/** Candle history ending at the current bucket (oldest first). `size` like "1m", "1h", "1D". */
function bars(ctx, instrumentId, size, limit, to) {
  if (to) return []; // no paging further back in the demo
  const m = /^(\d+)([mhDWM])$/.exec(size) ?? ["", "1", "h"];
  const mul = { m: 60, h: 3600, D: 86400, W: 604800, M: 2592000 }[m[2]] * Number(m[1]);
  const n = Math.min(limit || 300, 320);
  const nowS = Math.floor(ctx.now() / 1000);
  const end = Math.floor(nowS / mul) * mul;
  const out = [];
  for (let k = n - 1; k >= 0; k--) {
    const t = end - k * mul;
    const open = ctx.price(instrumentId, t * 1000);
    const closeT = k === 0 ? nowS : t + mul;
    const close = ctx.price(instrumentId, closeT * 1000);
    const wob = (hash(t + instrumentId) - 0.3) * Math.max(Math.abs(close - open), open * 0.0012 * Math.sqrt(mul / 60) * 0.35 + open * 0.0004);
    const wob2 = (hash(t * 3 + instrumentId) - 0.3) * Math.max(Math.abs(close - open), open * 0.0012 * Math.sqrt(mul / 60) * 0.35 + open * 0.0004);
    const dec = open < 1000 ? 2 : 1;
    const f = (v) => Number(v.toFixed(dec));
    out.push({
      t, o: f(open), h: f(Math.max(open, close) + Math.abs(wob)), l: f(Math.min(open, close) - Math.abs(wob2)), c: f(close),
      v: Math.round((open > 1000 ? 4 : 9000) * (0.5 + hash(t * 7 + instrumentId)) * Math.sqrt(mul / 60) * 1000) / 1000,
      origin: "venue", product: "ALPACA",
    });
  }
  return out;
}

const fixtures = {
  "GET /auth/me": () => me,
  "GET /instruments": (u) => {
    const term = (u.searchParams.get("search") ?? "").toLowerCase();
    return INSTRUMENTS.filter((i) => !term || i.symbol.toLowerCase().includes(term) || i.name.toLowerCase().includes(term))
      .map(({ px, prev, vol, ...rest }) => ({ ...rest, dividend_yield: 0 }));
  },
  "GET /watchlist": () => INSTRUMENTS.slice(0, 4).map((i) => ({ instrument_id: String(i.id), symbol: i.symbol, venue: i.venue, name: i.name })),
  "GET /futures/roots": [],
  "GET /marks": (u, req, ctx) =>
    (u.searchParams.get("instrument_ids") ?? "").split(",").filter(Boolean).map((id) => markRow(ctx, id)).filter(Boolean),
  "GET /market/bars": (u, req, ctx) => ({
    bars: bars(ctx, Number(u.searchParams.get("instrument_id")), u.searchParams.get("size") ?? "1h",
      Number(u.searchParams.get("limit") ?? 300), u.searchParams.get("to")),
    note: null,
  }),
  "GET /instruments/:id/derivatives": (u, req, ctx, p) =>
    Number(p.id) === 1001
      ? [{ kind: "options", venue: "OPRA", market_label: "OPRA", relay: { product: "ALPACA", label: "Alpaca" }, status: "ready", error: null, expiries: ctx.expiries, roots: ["ANT"], quotes_available: true }]
      : [],
  // The mock prices options at a 4 % rate, no dividend, expiring 21:00 UTC (16:00 New York).
  "GET /instruments/:id/options/model": (u) =>
    ({ risk_free_rate: 0.04, dividend_yield: 0, expires_at: `${u.searchParams.get("expiry")}T21:00:00Z` }),
  // A sweep finishes at once in the demo.
  "GET /instruments/:id/options/surface": (u, req, ctx, p) =>
    Number(p.id) === 1001 && ctx.state.sweep ? { points: sweptPoints(ctx), sweep: ctx.state.sweep } : { points: [], sweep: null },
  "POST /instruments/:id/options/surface/sweep": (u, req, ctx) => {
    const now = new Date(ctx.now()).toISOString();
    ctx.state.sweep = { state: "done", started_at: now, finished_at: now, expiries_done: ctx.expiries.length, expiries: ctx.expiries.length, points: 10 * ctx.expiries.length, unpriced: 0, error: null };
    return ctx.state.sweep;
  },
  "GET /instruments/:id/options": (u, req, ctx, p) => {
    const eIdx = ctx.expiries.indexOf(u.searchParams.get("expiry"));
    if (Number(p.id) !== 1001 || eIdx < 0) return [];
    const S = ctx.price(1001);
    const out = [];
    for (let s = 0; s < N_STRIKES; s++) {
      const K = strikeOf(s);
      if (K < S * 0.78 || K > S * 1.22) continue;
      const e = u.searchParams.get("expiry");
      out.push({
        strike: K,
        call: { instrument_id: OPT_BASE + eIdx * 1000 + s * 2, symbol: optionSymbol("ANT", e, K, true) },
        put: { instrument_id: OPT_BASE + eIdx * 1000 + s * 2 + 1, symbol: optionSymbol("ANT", e, K, false) },
      });
    }
    return out;
  },
  "GET /portfolios/:pid/venues": (u, req, ctx) => venueOptions(ctx, u.searchParams.get("instrument_id")),
  // The demo venues (Alpaca, Binance spot) have no margin account.
  "GET /portfolios/:pid/margin": { account: null, instrument: null },
  "GET /portfolios/:pid/positions": (u, req, ctx) => positionRows(ctx),
  "GET /portfolios/:pid/totals": (u, req, ctx) => totals(ctx),
  "GET /futures/roll-targets": [],
  "GET /alerts": [],
  "GET /approvals": [],
  "GET /orders": (u, req, ctx) => {
    const pid = u.searchParams.get("portfolio_id");
    const limit = Number(u.searchParams.get("limit") ?? 100);
    return ctx.state.orders.filter((o) => !pid || o.portfolio_id === pid)
      .slice().sort((a, b) => Date.parse(b.created_at) - Date.parse(a.created_at)).slice(0, limit);
  },
  "GET /orders/:id": (u, req, ctx, p) => {
    const o = ctx.state.orders.find((x) => x.order_id === p.id);
    return o ? { order_id: o.order_id, status: o.status } : { order_id: p.id, status: "filled" };
  },
  "GET /orders/:id/allocations": [],
  "GET /orders/:id/events": (u, req, ctx, p) => ctx.state.events.get(p.id) ?? [],
  "GET /orders/:id/tca": { status: "pending", reason: null },
  "POST /orders/submit": (u, req, ctx) => {
    const b = req.postDataJSON();
    const iid = Number(b.instrument_id);
    if (!decodeOption(ctx, iid)) {
      const q = quoteOf(ctx, iid);
      const px = b.limit_price ?? (b.side === "buy" ? q.ask : q.bid);
      const before = totals(ctx).currencies[0].gross_exposure;
      const now = r2(before + b.quantity * px);
      if (now > RISK.max_gross_exposure) {
        return { __status: 422, __text: `risk check failed [max_gross_exposure]: gross exposure ${now} > ${RISK.max_gross_exposure}` };
      }
    }
    const o = baseOrder(ctx, {
      order_id: b.order_id, iid: Number(b.instrument_id), side: b.side, qty: b.quantity, type: b.order_type, limit: b.limit_price, tMs: ctx.now(),
    });
    ctx.state.orders.push(o);
    logEvent(ctx, o, "order_submitted", "submitted", submittedSummary(o));
    ctx.state.lastSubmitted = o.order_id;
    notify(ctx, { type: "orders" });
    return { __status: 204 };
  },
  "POST /orders/cancel": (u, req, ctx) => {
    const o = ctx.state.orders.find((x) => x.order_id === req.postDataJSON().order_id);
    if (o) { o.status = "canceled"; o.leaves_qty = 0; o.updated_at = iso(ctx.now()); setTimeout(() => notify(ctx, { type: "orders" }), 400); }
    return { __status: 204 };
  },
  "POST /instruments/:id/derivatives/:venue/:kind/load": {},

  // ---- admin / recon (the "all matched" screens)
  "GET /admin/recon-breaks": [],
  "GET /admin/portfolios": [
    { id: PORTFOLIO_ID, code: "GLOBAL-MACRO", name: "Global Macro", status: "ACTIVE", base_currency: "USD", created_at: "2026-01-12T09:00:00Z", updated_at: "2026-01-12T09:00:00Z" },
  ],
  "GET /admin/accounts": [
    { id: ACCOUNT_ID, code: "alpaca-paper-main", broker_connection_code: "alpaca-paper", external_account_ref: "PA0000001", status: "active", created_at: "2026-01-12T09:00:00Z", updated_at: "2026-01-12T09:00:00Z" },
    { id: BINANCE_ACCOUNT_ID, code: "binance-testnet-spot", broker_connection_code: "binance-testnet", external_account_ref: "SPOT", status: "active", created_at: "2026-01-14T09:00:00Z", updated_at: "2026-01-14T09:00:00Z" },
  ],
  "GET /admin/broker-connections": [
    { code: "alpaca-paper", broker_code: "ALPACA", environment: "PAPER", status: "ACTIVE", created_at: "2026-01-12T09:00:00Z", updated_at: "2026-01-12T09:00:00Z" },
    { code: "binance-testnet", broker_code: "BINANCE", environment: "TESTNET", status: "ACTIVE", created_at: "2026-01-14T09:00:00Z", updated_at: "2026-01-14T09:00:00Z" },
  ],
  "GET /admin/broker-connections/:code/recon": (u, req, ctx) => ({
    default_portfolio_id: PORTFOLIO_ID, external_policy: "adopt", eod_lookback: "1w", intraday_poll_secs: 30,
  }),
  "GET /admin/broker-connections/:code/attribution-rules": [],
  "GET /admin/broker-connections/:code/credentials": { state: "configured" },
  "GET /admin/broker-connections/:code/universe": (u, req, ctx, p) => ({
    state: "loaded", count: p.code === "alpaca-paper" ? 14412 : 1486, reason: null,
    last_job: { id: "job-" + p.code, kind: "universe_load", subject: p.code, status: "succeeded", progress_done: 1, progress_total: 1, error: null,
      created_at: iso(ctx.now() - 86400000 * 3), started_at: iso(ctx.now() - 86400000 * 3), finished_at: iso(ctx.now() - 86400000 * 3 + 40000) },
  }),
  "GET /admin/venues": [
    { code: "ALPACA", name: "Alpaca", description: "US stocks, ETFs and options", docs_url: "", universe: "stocks and ETFs", multi_account: false,
      environments: [{ code: "PAPER", label: "paper trading account", keys_url: null }, { code: "LIVE", label: "live account", keys_url: null }], fields: [] },
    { code: "BINANCE", name: "Binance", description: "Spot crypto.", docs_url: "", universe: "spot markets", multi_account: false,
      environments: [{ code: "TESTNET", label: "Testnet", keys_url: null }, { code: "LIVE", label: "Live", keys_url: null }], fields: [] },
  ],
  "GET /admin/stream-health": (u, req, ctx) => [
    { broker_code: "ALPACA", environment: "PAPER", kind: "execution", transport: "websocket", state: "live", connected_since: iso(ctx.now() - 3 * 3600000), last_event_at: iso(ctx.now() - 40000), last_error: null, last_checked_at: iso(ctx.now() - 4000), next_retry_at: null, heartbeat_secs: 15 },
    { broker_code: "BINANCE", environment: "TESTNET", kind: "execution", transport: "fix", state: "live", connected_since: iso(ctx.now() - 5 * 3600000), last_event_at: iso(ctx.now() - 58 * 60000), last_error: null, last_checked_at: iso(ctx.now() - 6000), next_retry_at: null, heartbeat_secs: 30 },
  ],

  // ---- risk: limits, kill switch status
  "GET /risk/status": {
    portfolios: [{ portfolio_id: PORTFOLIO_ID, code: "GLOBAL-MACRO", state: "ACTIVE", state_scope: null }],
    halted_principals: [], events: [], kill_scopes: ["own", "managed", "all"],
  },
  "GET /admin/portfolio-limits": [{
    portfolio_id: PORTFOLIO_ID, code: "GLOBAL-MACRO", max_daily_loss: RISK.max_daily_loss, max_gross_exposure: RISK.max_gross_exposure,
    max_net_exposure: RISK.max_net_exposure, max_open_orders: RISK.max_open_orders, breach_action: "REDUCING", trading_state: "ACTIVE", state_scope: null,
  }],
  "GET /admin/risk-limits": [],
  "POST /admin/broker-connections/:code/sweep": (u, req, ctx) => ({
    requested_from: iso(ctx.now() - 7 * 86400000), obtained_from: iso(ctx.now() - 7 * 86400000), booked: 0, duplicates: 37, breaks: 0, failed: 0, errors: [],
  }),
};

// ---------------------------------------------------------------- notices on /api/updates

/** Tell every open cockpit that something changed: `{type:"orders"|"positions"|"alerts"|"resync"|"heartbeat"|"marks", instrument_ids?}`. */
export function notify(ctx, notice) {
  const msg = JSON.stringify(notice);
  for (const ws of ctx.updates) { try { ws.send(msg); } catch { /* socket gone */ } }
}

// ---------------------------------------------------------------- driving an order to filled

function applyFill(ctx, o, qty, px) {
  const sign = o.side === "buy" ? 1 : -1;
  const iid = Number(o.instrument_id);
  let p = ctx.state.positions.find((x) => x.iid === iid);
  if (!p) { p = { iid, qty: 0, avg: px, realized: 0 }; ctx.state.positions.push(p); }
  const mult = decodeOption(ctx, iid) ? 100 : 1;
  const delta = sign * qty;
  if (p.qty === 0 || Math.sign(p.qty) === Math.sign(delta)) {
    p.avg = (Math.abs(p.qty) * p.avg + qty * px) / (Math.abs(p.qty) + qty);
    p.qty += delta;
  } else {
    const closing = Math.min(Math.abs(p.qty), qty);
    p.realized += closing * mult * (px - p.avg) * Math.sign(p.qty);
    p.qty += delta;
    if (p.qty !== 0 && Math.sign(p.qty) === Math.sign(delta)) p.avg = px;
  }
  p.qty = Math.round(p.qty * 1e8) / 1e8;
}

function pushTrade(ctx, iid, px, size, side) {
  const frame = JSON.stringify({ type: "trades", items: [{ p: px, s: size, side, t: ctx.now() }] });
  for (const s of ctx.streams) if (s.id === Number(iid)) { try { s.ws.send(frame); } catch { /* gone */ } }
}

/**
 * Walk an order the cockpit just submitted through routed -> partially_filled -> filled,
 * sending the same notices the real OMS sends so the blotter, positions and totals refetch.
 *
 *   await fillOrder(ctx)                                   // the last submitted order
 *   await fillOrder(ctx, { orderId, routedMs: 1200, partialMs: 2200, partialFrac: 0.4 })
 *
 * Timeline (defaults): submitted now -> routed after `routedMs` -> partially filled
 * `partialMs` later -> filled `fullMs` after that. Resolves when filled.
 */
export async function fillOrder(ctx, { orderId, routedMs = 1000, partialMs = 1800, fullMs = 2200, partialFrac = 0.4 } = {}) {
  const id = orderId ?? ctx.state.lastSubmitted;
  const o = ctx.state.orders.find((x) => x.order_id === id);
  if (!o) throw new Error(`fillOrder: no order ${id}`);
  const iid = Number(o.instrument_id);
  const touch = (extra) => { Object.assign(o, extra, { updated_at: iso(ctx.now()) }); };
  const fillPx = () => {
    const q = quoteOf(ctx, iid);
    const raw = o.side === "buy" ? q.ask : q.bid;
    if (o.limit_price == null) return r2(raw);
    return r2(o.side === "buy" ? Math.min(raw, o.limit_price) : Math.max(raw, o.limit_price));
  };
  const dec = o.original_qty % 1 === 0 ? 0 : 4;
  const chunk = (fr) => (dec === 0 ? Math.max(1, Math.floor(o.original_qty * fr)) : r4(o.original_qty * fr));

  await sleep(routedMs);
  touch({ status: "routed" });
  logEvent(ctx, o, "order_routed", "routed", `routed to ${venueOf(o)} as ${o.order_id.slice(0, 8)}`);
  notify(ctx, { type: "orders" });

  await sleep(partialMs);
  const q1 = chunk(partialFrac);
  const px1 = fillPx();
  applyFill(ctx, o, q1, px1);
  const fee = (qty, px) => r2(Math.max(1, qty * px * 0.00008));
  touch({ status: "partially_filled", cum_qty: q1, leaves_qty: r4(o.original_qty - q1), avg_px: px1, trade_time: iso(ctx.now()), booked_at: iso(ctx.now()), fees: [{ currency: "USD", amount: fee(q1, px1) }] });
  logEvent(ctx, o, "order_partially_filled", "partially_filled",
    `partially filled ${q1} @ ${px1} on ${venueOf(o)} (${q1} cumulative, ${r4(o.original_qty - q1)} working, avg ${px1})`);
  pushTrade(ctx, iid, px1, q1, o.side);
  notify(ctx, { type: "orders" }); notify(ctx, { type: "positions" });

  await sleep(fullMs);
  const q2 = r4(o.original_qty - q1);
  const px2 = fillPx();
  applyFill(ctx, o, q2, px2);
  const avg = r2((q1 * px1 + q2 * px2) / o.original_qty);
  touch({ status: "filled", cum_qty: o.original_qty, leaves_qty: 0, avg_px: avg, trade_time: iso(ctx.now()), booked_at: iso(ctx.now()), fees: [{ currency: "USD", amount: fee(o.original_qty, avg) }] });
  logEvent(ctx, o, "order_filled", "filled", `filled ${q2} @ ${px2} on ${venueOf(o)} (${o.original_qty} cumulative, avg ${avg})`);
  pushTrade(ctx, iid, px2, q2, o.side);
  notify(ctx, { type: "orders" }); notify(ctx, { type: "positions" });
  return o;
}

// ---------------------------------------------------------------- WebSocket mocks

function bookFrame(ctx, iid) {
  const q = quoteOf(ctx, iid);
  const t = Math.floor(ctx.now() / 1000);
  const levels = (start, dir) => Array.from({ length: 10 }, (_, k) => {
    const px = start + dir * q.tick * k;
    const dec = q.tick < 0.1 ? 2 : 1;
    const base = q.i.asset_class === "crypto" ? 0.4 : 300;
    return [Number(px.toFixed(dec)), r4(Math.round(base * (0.3 + hash(t * 31 + k * 7 + iid * (dir + 3))) * 100) / 100)];
  });
  return { type: "book", bids: levels(q.bid, -1), asks: levels(q.ask, 1), top_only: false, delayed: false, ts: ctx.now() };
}

function mockMarketStream(ctx, ws) {
  const url = new URL(ws.url());
  const iid = Number(url.searchParams.get("instrument_id"));
  const sess = { ws, id: iid, watched: [] };
  ctx.streams.add(sess);
  const send = (f) => { try { ws.send(JSON.stringify(f)); } catch { /* closed */ } };
  const i = byId(iid);
  send({
    type: "status", note: null,
    products: [i?.asset_class === "crypto" ? { code: "BINANCE", label: "Binance", rank: 1, bars: ["1m", "5m", "15m", "1h", "4h", "1D"], trades: true, depth: 10, delayed: false } : { code: "ALPACA", label: "Alpaca", rank: 1, bars: ["1m", "5m", "15m", "1h", "4h", "1D"], trades: true, depth: 10, delayed: false }],
    session: i?.asset_class === "crypto" ? null : { tz: "America/New_York", open: "09:30", close: "16:00" },
  });
  const tick = () => {
    if (!i) return;
    send(bookFrame(ctx, iid));
    const q = quoteOf(ctx, iid);
    const side = hash(Math.floor(ctx.now() / 700)) > 0.5 ? "buy" : "sell";
    send({ type: "trades", items: [{ p: side === "buy" ? q.ask : q.bid, s: i.asset_class === "crypto" ? r4(0.01 + hash(ctx.now()) * 0.3) : Math.round(10 + hash(ctx.now() / 3) * 400), side, t: ctx.now() }] });
    const bar = bars(ctx, iid, "1m", 1)[0];
    send({ type: "bar", t: bar.t, o: bar.o, h: bar.h, l: bar.l, c: bar.c, v: bar.v, origin: "venue", product: i?.asset_class === "crypto" ? "BINANCE" : "ALPACA" });
  };
  const quotes = () => {
    if (!sess.watched.length) return;
    send({ type: "quotes", items: sess.watched.map((id) => { const q = quoteOf(ctx, id); return { id, bid: q.bid, ask: q.ask, last: q.last, delayed: false, refused: null }; }) });
  };
  tick();
  const t1 = setInterval(tick, 900).unref();
  const t2 = setInterval(quotes, 1000).unref();
  const t3 = setInterval(() => send({ type: "heartbeat" }), 10000).unref();
  ws.onMessage((m) => {
    try {
      const msg = JSON.parse(String(m));
      if (msg.type === "watch") { sess.watched = msg.instrument_ids ?? []; quotes(); }
    } catch { /* not ours */ }
  });
  ws.onClose(() => { clearInterval(t1); clearInterval(t2); clearInterval(t3); ctx.streams.delete(sess); });
}

function mockUpdates(ctx, ws) {
  ctx.updates.add(ws);
  const beat = setInterval(() => { try { ws.send(JSON.stringify({ type: "heartbeat" })); } catch { /* closed */ } }, 10000).unref();
  // prices move: keep P&L and Day P&L ticking like a live book
  const marks = setInterval(() => {
    const ids = [...new Set(ctx.state.positions.map((p) => String(p.iid)))].map(Number);
    try { ws.send(JSON.stringify({ type: "marks", instrument_ids: ids })); } catch { /* closed */ }
  }, 2500).unref();
  ws.onClose(() => { clearInterval(beat); clearInterval(marks); ctx.updates.delete(ws); });
}

// ---------------------------------------------------------------- install

function matchRoute(method, path) {
  const exact = fixtures[`${method} ${path}`];
  if (exact !== undefined) return { fx: exact, params: {} };
  for (const key of Object.keys(fixtures)) {
    const [m, pat] = key.split(" ");
    if (m !== method || !pat.includes(":")) continue;
    const a = pat.split("/"), b = path.split("/");
    if (a.length !== b.length) continue;
    const params = {};
    if (a.every((seg, n) => (seg.startsWith(":") ? ((params[seg.slice(1)] = decodeURIComponent(b[n])), true) : seg === b[n]))) return { fx: fixtures[key], params };
  }
  return null;
}

/**
 * Route every /api request and websocket of `page` to the fake OMS. Call before page.goto.
 * Returns the context: `{ seen, state, now(), price(id), notify... }` — pass it to fillOrder.
 * `seen` lists "METHOD /path?query" the mock had no fixture for (answered [] / {}).
 */
export async function installMock(page, { at = lastMarketMorning(), log = false } = {}) {
  const ctx = makeCtx(at);
  ctx.log = log;
  if (at) await page.clock.install({ time: at });
  await page.route((u) => u.pathname.startsWith("/api/"), (route) => {
    const req = route.request();
    const u = new URL(req.url());
    const path = u.pathname.slice(4);
    const hit = matchRoute(req.method(), path);
    let body;
    if (hit) body = typeof hit.fx === "function" ? hit.fx(u, req, ctx, hit.params) : hit.fx;
    if (body === undefined) { ctx.seen.add(`${req.method()} ${path}${u.search}`); body = req.method() === "GET" ? [] : {}; }
    if (log) console.log(req.method(), path + u.search);
    if (body && body.__status === 204) return route.fulfill({ status: 204 });
    if (body && body.__status) return route.fulfill({ status: body.__status, contentType: "text/plain", body: body.__text ?? "" });
    route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify(body) });
  });
  await page.routeWebSocket((u) => u.pathname.startsWith("/api/"), (ws) => {
    const path = new URL(ws.url()).pathname;
    if (path === "/api/updates") mockUpdates(ctx, ws);
    else if (path === "/api/market/stream") mockMarketStream(ctx, ws);
    else ctx.seen.add(`WS ${path}`);
  });
  return ctx;
}

/**
 * Browser-context setup that makes the cockpit look right at 1600x1000. Call on the
 * context BEFORE creating pages / installMock:
 *   const context = await browser.newContext({ viewport: {width:1600,height:1000}, colorScheme: "dark",
 *                                              timezoneId: "America/New_York", locale: "en-US" });
 *   await prepareContext(context);
 * It (1) widens the Trade screen's left column and gives the
 * blotter more height, (2) hides the blotter's Booked / Updated / Leaves / Progress / Slippage
 * columns so Instrument, Side, Status, Qty, Avg px fit without sideways scrolling.
 * (The unmodified blotter is ~1700 px wide.)
 */
export async function prepareContext(context, { hideColumns = ["Booked", "Updated", "Leaves", "Progress", "Slippage"], hideSampleBadge = false } = {}) {
  await context.addInitScript(({ hide, hideBadge }) => {
    localStorage.setItem("react-resizable-panels:trade-row:left:side", JSON.stringify({ side: 21, left: 79 }));
    localStorage.setItem("react-resizable-panels:trade-left:chart:bottom", JSON.stringify({ chart: 56, bottom: 44 }));
    let queued = false;
    const apply = () => {
      queued = false;
      if (hideBadge) for (const b of document.querySelectorAll("[data-slot=badge]")) if (b.textContent.trim() === "Sample data") b.style.display = "none";
      for (const table of document.querySelectorAll("table")) {
        const heads = [...table.querySelectorAll("thead th")];
        const cols = heads.map((h, n) => (hide.includes(h.textContent.trim()) ? n : -1)).filter((n) => n >= 0);
        if (!cols.length) continue;
        for (const row of table.querySelectorAll("tr")) {
          const cells = row.children;
          for (const n of cols) if (cells[n] && cells.length === heads.length) cells[n].style.display = "none";
        }
      }
    };
    new MutationObserver(() => { if (!queued) { queued = true; requestAnimationFrame(apply); } })
      .observe(document, { childList: true, subtree: true });
  }, { hide: hideColumns, hideBadge: hideSampleBadge });
}

export { fixtures };
