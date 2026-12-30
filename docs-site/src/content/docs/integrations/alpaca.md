---
title: Alpaca
description: Route US equities and options to Alpaca, paper or live, and price US stocks from its SIP feed.
---

Alpaca is the quickest way to a working setup: free paper trading, US equities and
options, REST order entry and a streaming execution feed.

## What it covers

| | |
|---|---|
| Order entry | REST |
| Executions | Alpaca's trade-updates stream: fills, partial fills, cancels, rejects |
| Instruments | US equities and ETFs; US options (listed when you open an underlying's Options tab) |
| Catalog | Admin Panel → Connectivity → Broker connections → **Instrument universe** |
| Prices | US stocks: live SIP quotes (Algo Trader Plus), closes and bars (every plan). See [Market data](#market-data) |

## Credentials

Create a broker connection with **Alpaca** as the venue; its credentials drawer opens
with these fields:

| Field | What it is | Where to get it |
|---|---|---|
| API key ID | Identifies your key; starts with `PK` for paper, `AK` for live | The API Keys panel on your [paper](https://app.alpaca.markets/paper/dashboard/overview) or [live](https://app.alpaca.markets/brokerage/dashboard/overview) dashboard |
| Secret key | The key's secret | Shown once, when you generate the key; if you lost it, generate a new key |

Paper and live accounts have separate keys.

Enter them in the Admin Panel under **Connectivity → Broker connections → alpaca-paper → Credentials**
(**Test**, then **Save**). They are stored encrypted with your
[master key](/operations/master-key-and-backups/), never in a file. Apply them to a
running server without a restart:

```sh
# the host token is the file host-token next to your oms.toml (default ~/.config/oms/host-token);
# the server accepts it from this machine only
curl -s -X POST localhost:3001/admin/connections/reload \
  -H "Authorization: Bearer $(cat ~/.config/oms/host-token)"
```

`alpaca-paper` should report `Registered`.

### Paper or live

`ALPACA_ENV` chooses which Alpaca connection the OMS uses: `PAPER` (the default) or
`LIVE`. The connection is named after it — `alpaca-paper` or `alpaca-live` — and holds
that environment's keys.

```sh
ALPACA_ENV=LIVE
```

## Loading instruments

Saving the credentials offers to load Alpaca's instrument universe — every tradable US
equity and ETF it lists, about 14,400 — as a background job that takes a few seconds.
After that, the **Instrument universe** column on **Broker connections** shows its state
(○ Not loaded, ◐ Loading, ● Loaded, ◑ Partial, ✕ Failed) with **Load**, **Reload**,
**Load again** or **Retry**. **Jobs** in the top bar has each load's progress and log.

At startup, a connection with credentials whose instruments were never loaded gets a
load automatically; `OMS_SYNC_ON_BOOT=never` turns that off.

From a terminal, the same load is:

```sh
oms setup sync-broker --broker alpaca
```

Option chains are not part of the universe. Alpaca lists an underlying's US options
when its Options tab is opened, if Alpaca is enabled for the US options market (OPRA)
in Data feeds.

## Market data

While an Alpaca connection is registered, the OMS reads US stock prices on its keys (the
live connection's, if there is one, else paper's; both see the same data):

| | Basic | Algo Trader Plus |
|---|---|---|
| Live quotes (SIP, the consolidated tape) | refused by Alpaca | yes |
| Closes (SIP daily bar) | yes | yes |
| Bars 1m, 1h, 1D (SIP history) | yes, up to 15 minutes ago | yes |

Alpaca's free IEX feed prices one exchange, not the US market, so the OMS never uses it.
On Basic, the Data feeds board shows the Alpaca chip as **down** with Alpaca's reason, and
the OMS retries every 30 seconds in case the plan changes. Rank another source (IBKR or
Databento `EQUS.MINI`) first for live prices. Alpaca allows one market-data stream per
account, so another program streaming on the same keys takes the stream away from the OMS.

Alpaca relays the US stock venues (XNAS, XNYS, ARCX, XASE, BATS, IEXG, OTCM). It does not
price options; their prices come from another product, such as
[Databento OPRA](/integrations/databento/).

## Data plan

When you **Save** or **Test** the credential, the OMS detects your plan (Basic or
Algo Trader Plus).

The drawer's **Data plan** section shows it, with a **Re-check** button, and lets you choose **Auto
(detect)** or set a plan by hand. A plan set by hand still shows what was last detected
beneath it. Clearing the credential forgets the detected plan. See
[Market data](/concepts/market-data/#data-plans).

## Trading on Alpaca

An admin grants a portfolio the Alpaca connection under **Portfolios → Venues**; see
[Grants](/configuration/login/#grants). Without it, the portfolio cannot trade on Alpaca.

## Limits

- **No live prices on Basic.** Alpaca refuses SIP quotes to a Basic plan, and IEX is
  never used. Closes, Day P&L and charts still work.
- **No option prices from Alpaca.** Options are priced from another product for OPRA.
- A handful of Alpaca assets on exchanges the OMS has no venue code for (for example
  `TXSE`) are skipped during sync, with a warning naming them.
- Market orders outside US market hours wait at Alpaca for the open (`day`) — they show
  `routed` until then.
- Fees: Alpaca charges no commission, so none is booked; see [Fees](/concepts/fees/).
