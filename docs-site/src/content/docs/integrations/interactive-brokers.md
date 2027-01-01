---
title: Interactive Brokers
description: Trade Interactive Brokers through the TWS API (recommended) or an experimental FIX session.
---

There are two ways to reach Interactive Brokers. The TWS API connection is the
recommended one. The [FIX session](#fix-session-experimental) is experimental.

## TWS API connection

You run IB Gateway (or TWS), logged into your IBKR account. The OMS connects to it
and trades through the TWS API. You pick the instruments you want to trade from IBKR's
own contract search and import them.

### What you need

- An IBKR account. Start with a paper account.
- IB Gateway or TWS, running where the OMS can reach it, logged in, with the API
  enabled. You can run it in any of these ways:
  - the Docker image `ghcr.io/gnzsnz/ib-gateway`, with `TWS_USERID`, `TWS_PASSWORD`
    and `TRADING_MODE` (`paper` or `live`) set. It serves the API on port 4004
    (paper) or 4003 (live). When the OMS runs in Docker too (the
    [Docker Compose install](/getting-started/installation/)), put it on the same
    network and use its service name as the host.
  - IBKR's IB Gateway installer, on the OMS's machine or another one.
  - TWS, with **Enable ActiveX and Socket Clients** on (Configure > API > Settings).

  By default, IB Gateway installed from IBKR listens on 4002 (paper) or 4001 (live), and
  TWS on 7497 (paper) or 7496 (live). If the OMS is on another machine, add its address
  to **Trusted IPs** in the API settings.

### Create the connection

Create a broker connection with **Interactive Brokers (TWS API)** as the venue. Start
with the **paper** environment. In its credentials drawer, set **Gateway address** to
the gateway's `host:port`, for example `ib-gateway:4004` or `127.0.0.1:4002`. The IBKR
login lives in your gateway, not in the OMS.

The connection's status shows `connecting`, `live`, `down` or `stopped`. The message
beside it (hover the status) says why:

| Status | Message | Meaning |
|---|---|---|
| connecting | IB Gateway connection lost; reconnecting | The socket to the gateway dropped and is being reconnected (up to two minutes). |
| down | IB Gateway at ib-gateway:4004 not reachable: ... | The gateway is not running, not logged in yet, or did not answer within 15 seconds. The OMS keeps trying. |
| down | IB Gateway lost its connection to IBKR | The gateway is up but lost IBKR (its daily restart, a network drop). The OMS resumes when it is back. |
| down | IB Gateway did not answer the heartbeat ... | The gateway stopped answering; the OMS reconnects. |
| stopped | set the Gateway address ... | The connection has no Gateway address. Set it and save. |
| stopped | port 4003 is IB Gateway's live port; a PAPER connection uses 4004 (or the reverse) | The address points at the other environment's port. Fix it and save. |
| stopped | IB Gateway at ... is logged into a live account but this connection is PAPER (or the reverse) | The gateway's trading mode does not match the connection's environment. Fix it and save the credentials again. |

The gateway's login may need approval in the IBKR Mobile app (two-factor
authentication). Until the gateway is logged in, the connection typically shows `down`
with `IB Gateway at … not reachable`.

IBKR restarts its gateways once a day. The OMS reconnects when the gateway is back, so
you don't need to do anything.

Repeated failed logins can lock the account. Give a gateway in Docker a capped restart
policy instead of "always", and stop it before you fix a bad login.

Each gateway serves one environment. With the Docker image's ports, a PAPER connection
uses port 4004 and a LIVE one 4003, and saving the other environment's port is refused.
On connecting, the OMS also checks the accounts the gateway is logged into (paper account
ids start with `D`). A PAPER connection on a live account, or a LIVE connection on a paper
one, is `stopped` until you fix it and save the credentials again.

**Test** in the credentials drawer tells you whether the gateway answers, whether it is
logged in, and to which kind of account. If the OMS already has a session to that address,
the test uses it. Otherwise it connects briefly as API client id 999 (998 when the
connection itself uses 999), and tells you if another API client holds that id.

If an older OMS ran IB Gateway for you on this host, remove its container with
`docker rm -f oms-ibgw-<connection code, lowercase>`
(`docker ps -a --filter name=oms-ibgw` lists it). IBKR allows one session per user, so the
old gateway would keep logging your own gateway out.

Never expose the API port to the internet. Anyone who reaches it can trade on
the account.

### Instruments

Each instrument is an IBKR contract, identified by its IBKR contract id (conId) and
listed under its listing exchange's MIC, for example `XETR` for SAP. Orders always go
out by conId, and stock orders are routed through IBKR's SMART router.

To import from the Admin Panel:

1. Open **Connectivity → Broker connections** and press **Import instruments** on the
   IBKR_TWS connection.
2. Choose a CSV file and check the preview.
3. Pick a contract for any ambiguous row, then save.

The same dialog has a search for single instruments.

The CSV needs a header with a `symbol` or `conid` column. The `exchange` and `currency`
columns narrow the search, and a `conid` picks an exact contract. Leave `exchange` empty
to match a contract on any exchange.

```csv
symbol,exchange,currency
AAPL,,USD
SAP,XETR,EUR
VOD,XLON,GBP
```

`exchange` takes a MIC or an IBKR exchange code. The OMS knows these:

| Exchange | MIC | IBKR code |
|---|---|---|
| Nasdaq | XNAS | NASDAQ |
| NYSE | XNYS | NYSE |
| NYSE Arca | ARCX | ARCA |
| NYSE American | XASE | AMEX |
| Cboe BZX | BATS | BATS |
| Xetra | XETR | IBIS |
| Frankfurt | XFRA | FWB |
| London | XLON | LSE |
| Paris | XPAR | SBF |
| Amsterdam | XAMS | AEB |
| Swiss | XSWX | EBS |
| Milan | XMIL | BVME |
| Madrid | XMAD | BM |
| Stockholm | XSTO | SFB |
| Toronto | XTSE | TSE |
| Hong Kong | XHKG | SEHK |
| Australia | XASX | ASX |
| Tokyo | XTKS | TSEJ |

An import takes at most 1000 rows per request.

To import from a terminal instead, with the OMS running and connected:

```sh
oms setup sync-broker --symbols symbols.csv
```

This uses the paper environment unless `IBKR_TWS_ENV=LIVE` is set. It saves the rows
that match exactly one contract, prints the ambiguous and not-found ones, and then exits
with an error. Add a `conid` column to settle those rows.

A nightly refresh at 06:00 UTC updates the imported stocks and options, and marks any
whose conId IBKR no longer knows as untradeable. It uses the same `IBKR_TWS_ENV`
environment. If that connection isn't up, it retries every 10 minutes for up to 2 hours.

### Prices

The TWS connection streams live quotes, within IBKR's limits, for the listings the OMS
needs: the ones you hold, have open orders on, are looking at or keep on a watchlist.
IBKR is one of the data products a venue can have. See
[Market data](/concepts/market-data/).

The OMS opens up to 90 market-data lines. When they are all taken, held listings come
first, then listings with open orders, then listings someone is looking at, then
watchlists. A listing that ranks higher takes the line of one that ranks lower. A listing
left without a line has no IBKR quote and shows "IBKR line limit" until a line frees up.
A listing that nothing needs any more gives its line back at once.

Without a market-data subscription for a venue, IBKR sends delayed data. The OMS uses it
and labels it delayed. When IBKR refuses a line, the OMS shows the reason.

The OMS sends at most 40 TWS messages per second. Rebuilding the lines can delay an order
send by up to about 2 seconds. Cancels are never delayed.

### Futures

CME index futures trade through the TWS API connection: **ES**, **MES** and **NQ** on
CME (`XCME`). The OMS loads their contracts once a day, and on demand with
`POST /admin/futures/sync` (admin), from the first contract source in the market's Data
feeds order (IBKR, while it is connected). Each root is a row in the `future_root`
table, so to add another root you add a row there. The row's code is the symbol IBKR
knows the root by.

### Options

While connected, IBKR lists US options (the `OPRA` market) when an underlying's Options
tab is opened, and routes orders for any US option, whichever source listed it: the OMS
looks up IBKR's contract on the first order.

To get the current front-month future, type the root, for example `ES`, in instrument
search. The front contract switches on the roll date, which is the last
trade date minus 8 days, in Chicago time.

When you hold a contract, the OMS raises a `ROLL_DUE` alert
`roll_warn_days` (3) days before its roll date. The cockpit shows a badge on the
position and a banner. Alerts are also published to the Kafka `oms.alerts` topic
(change it with `KAFKA_ALERTS_TOPIC`; key = portfolio id, value = the alert as JSON),
listed by `GET /alerts` and acknowledged with `POST /alerts/{id}/ack`, which needs the
right to trade the portfolio. **Dismiss** acknowledges the alert and hides the banner.
The position keeps its **Roll** action, including after the roll date.

The roll dialog sends one IBKR combo (BAG) order on the calendar
spread. For a long position it sells the held contract and buys the next; for a short
position it buys the held contract back and sells the next. The legs appear as child
orders of the roll order. The spread price is the net debit per spread, buy-leg prices
minus sell-leg prices, and it can be negative. It must be a multiple of the root's
spread tick (`future_root.spread_tick`, 0.05 index points for ES, MES and NQ); the
dialog's suggested price is rounded to it. Quantities are whole contracts, and a roll is
a day order, market or limit. The OMS never rolls a position on its own.

Limits:

- Live CME data needs an IBKR subscription; without one the data is delayed.
- The [FIX session](#fix-session-experimental) refuses futures.
- When IBKR gives no last-trade time, the expiry instant is approximated from the
  venue's calendar.
- Option chains are in the Trade page's [Options tab](/trade/order-entry/#options-and-futures-tabs).
- This connection doesn't trade perpetual futures.

### Getting option prices from IBKR

Use this list when the Options tab shows no live prices.

1. The IBKR user needs a US options data subscription (OPRA). Add it in IBKR Client
   Portal, under Settings, **Market Data Subscriptions**. The underlying needs a US
   equity feed too.
2. Sign the **Market Data API Acknowledgement** in Client Portal, under Settings,
   **Market Data Subscriptions**. Without it, the API gets no live data, even when TWS
   shows prices. Sign it as the live user.
3. For a paper account, turn on "Share real-time market data subscription with paper
   trading account" in Client Portal. The paper user must be the user the OMS connects as.
4. IBKR gives one market data session to each user. Close TWS, Client Portal trading and
   any other API client that uses the same user. If you do not, IBKR refuses the line
   (error 10197).
5. US options trade 09:30 to 16:00 New York time, Monday to Friday. Outside these hours
   the chain shows the last close and no live prices. The check does not know market
   holidays.
6. Read the status line above the chain.

On the Options tab, the expiry buttons are **Next**, **1W**, **1M**, **3M** and **6M**.
Each picks the first listed date on or after that distance from today. **Other date**
opens a date picker. The at-the-money strike comes from the underlying's live mid. If
there is none, the OMS uses the live last trade, then the latest chart bar's close, then
the stored price (last mark or close).

| Status | Meaning |
| --- | --- |
| Live | Prices come in real time. |
| Delayed | All prices are delayed by about 15 minutes. Subscribe to OPRA for live prices. |
| Not subscribed | IBKR refused the lines with 354 or 10168. |
| Closed | The US options market is shut. The chain shows the last close. |
| Waiting | The market is open and no price has come yet. |
| Refused | IBKR refused the lines with another code. The status shows the code. |

IBKR refusal codes:

- **354**: you are not subscribed to this market data.
- **10168**: you are not subscribed, and delayed data is not enabled.
- **10197**: another session uses this login and has the live market data line.
- **200**: IBKR has no such contract. Check the expiry, strike and right.

The [Data feeds](/concepts/market-data/#data-plans) page and the connection's **Data
plan** section show what the OMS learned about your subscriptions. For IBKR it learns
this from the quotes it receives (see [Data plan](#data-plan)).

### Market data licence

IBKR market data comes with your IBKR account, under IBKR's terms. OpenOMS does not
include or resell any market data. Read the terms that you signed with IBKR. In short:

- Bring your own data. Each OMS connects to its own IBKR account and uses that
  account's subscriptions.
- Non-professional subscriptions are for one
  person. If several OMS users see prices from one IBKR account, each user usually
  needs their own subscription, often a professional one. Ask IBKR which one applies
  to you.
- Do not share the data. Do not publish IBKR prices, charts or exports, or put
  them on systems that other parties can open.
- The Market Data API Acknowledgement allows use for trading in your own IBKR
  accounts only.

This is a summary, not legal advice. IBKR's agreements apply.

### Currencies, P&L and limits

Amounts are booked in each instrument's own currency. The Positions page shows them in
the portfolio's base currency when there is a rate; see
[Base currency](/concepts/base-currency/). 
The default notional limits are in US dollars, and this connection doesn't apply them to
instruments in other currencies. For a non-USD instrument (USDT and USDC count as USD),
only quantity limits apply unless you set a notional limit on that instrument. The price
band is not applied on this connection.

Commissions are booked as fees; see [Fees](/concepts/fees/).

### Known gaps

- After a long outage, fills from before the current day come back as totals instead of
  individual fills.
- A cancel while the gateway is disconnected is refused with a temporary error; it is
  never queued.
- Orders placed by other API clients are visible only if IB Gateway's Master API client
  ID equals the connection's API client id. Orders entered by hand in TWS are seen with
  client id 0 and adopted like any external order; see
  [Reconciliation](/concepts/reconciliation/).

## Credentials

For the TWS API connection, in the connection's credentials drawer:

| Field | What it is | Default |
| --- | --- | --- |
| Gateway address: host:port of your IB Gateway or TWS (e.g. ib-gateway:4004 paper / :4003 live, or 127.0.0.1:4002 for a local gateway) | `host:port` of your IB Gateway or TWS, e.g. `ib-gateway:4004` (paper), `ib-gateway:4003` (live) or `127.0.0.1:4002` for a local gateway. Required. | |
| API client id (0 also sees orders entered in TWS; to see other API clients' orders set IB Gateway's Master API client ID to this value) | The client id the OMS connects with. With 0 it also sees orders entered by hand in TWS. To see orders placed by other API clients, set IB Gateway's **Master API client ID** to the same value. | `0` |

The FIX session's fields are listed under [FIX session](#fix-session-experimental).

## FIX session (experimental)

The OMS can run a FIX order-entry session to Interactive Brokers, using the QuickFIX
engine built into the binary. QuickFIX handles logon, heartbeats, sequence numbers,
TLS and reconnects. Sequence numbers reset at each logon, so messages missed during an
outage aren't resent. Instead, the OMS asks IBKR for the open orders after every logon
and on a timer. The session sends market and limit orders for spot instruments only.

:::caution[Experimental]
There is no catalog sync for the FIX connection. `oms setup sync-broker` does not
support it, so no command creates the IBKR mapping an order needs to route. Order entry
works only for instruments that already have one. Use the TWS API connection above unless
you specifically need FIX.
:::

### Credentials

IBKR gives you the FIX session details when they enable FIX for your account. Create a
broker connection in the Admin Panel with **Interactive Brokers** as the venue; its
credentials drawer asks for:

| Field | What it is | Default |
|---|---|---|
| Password | Your FIX session password | |

and, under **FIX session**:

| Field | What it is | Default |
|---|---|---|
| Host | Your IBKR FIX gateway's host | |
| Port | Its port | |
| SenderCompID | Your side of the session, assigned by IBKR | |
| TargetCompID | IBKR's side of the session | `IBKR` |
| TLS | Encrypt the session; leave on unless IBKR says otherwise | on |

Then restart the OMS. A FIX session starts at boot and cannot be swapped while the OMS
is running.

## Data plan

The OMS learns your IBKR market-data entitlements from the quote lines the TWS
connection receives. A venue whose quotes arrive live is realtime, one whose quotes
arrive delayed is delayed, and one where IBKR refuses every line for lack of a
subscription is not subscribed. The connection drawer's **Data plan** section and the
Data feeds board show these as **observed**. There is nothing to configure. See
[Market data](/concepts/market-data/#data-plans).
