---
title: Alpaca
description: Route US equities and options to Alpaca, paper or live.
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
| Prices | Not from Alpaca — see [Limits](#limits) |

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

## Data plan

Alpaca's market data depends on your subscription. **Basic** gives the IEX feed, which is
a different market from the exchange you trade on, so it is never used for marks.
**Algo Trader Plus** gives the SIP feed (the consolidated tape), which could price US
listings. The OMS has no Alpaca feed yet, so with Algo Trader Plus the Data feeds board
shows Alpaca as a broker relay that is **listed only**: it is not used for marks or
closes.

When you **Save** or **Test** the credential, the OMS detects your plan. The drawer's
**Data plan** section shows it, with a **Re-check** button, and lets you choose **Auto
(detect)** or set a plan by hand. A plan set by hand still shows what was last detected
beneath it. Clearing the credential forgets the detected plan. See
[Market data](/concepts/market-data/#data-plans).

## Trading on Alpaca

An admin grants a portfolio the Alpaca connection under **Portfolios → Venues**; see
[Grants](/configuration/login/#grants). Without it, the portfolio cannot trade on Alpaca.

## Limits

- **No Alpaca prices.** Alpaca's IEX feed is a different market from the exchange you
  trade on, so the OMS never uses it for a mark. Equity, ETF and option positions are
  priced from another product for their venue, such as
  [IBKR](/integrations/interactive-brokers/) or [Databento OPRA](/integrations/databento/).
  See [Market data](/concepts/market-data/).
- **No Alpaca closes.** The OMS has no Alpaca close source, so a stock you hold only
  through Alpaca, with no other product for its venue, has no previous close and no
  Day P&L.
- A handful of Alpaca assets on exchanges the OMS has no venue code for (for example
  `TXSE`) are skipped during sync, with a warning naming them.
- Market orders outside US market hours wait at Alpaca for the open (`day`) — they show
  `routed` until then.
- Fees: Alpaca charges no commission, so none is booked; see [Fees](/concepts/fees/).
