---
title: Alpaca
description: Route US equities and options to Alpaca, paper or live, and price US stocks from its SIP feed.
---

Alpaca offers free paper trading, which makes it a quick way to get a working setup. The
OMS trades US equities and options on it, sends orders over REST and receives executions
on Alpaca's stream.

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
[master key](/operations/master-key-and-backups/), never in a file. Saving applies them to
the running server, so you don't need to restart. To reload all stored credentials by
hand, run:

```sh
# the host token is the file host-token next to your oms.toml (default ~/.config/oms/host-token);
# the server accepts it from this machine only
curl -s -X POST localhost:3001/admin/connections/reload \
  -H "Authorization: Bearer $(cat ~/.config/oms/host-token)"
```

`alpaca-paper` should report `Registered`.

### Paper or live

`ALPACA_ENV` is `PAPER` (the default) or `LIVE`. It chooses the Alpaca connection that
the OMS creates at startup (`alpaca-paper` or `alpaca-live`) and loads instruments
through. Each connection holds its own environment's keys, and an order goes to the paper
or live account of the connection the portfolio is granted.

```sh
ALPACA_ENV=LIVE
```

## Loading instruments

Saving the credentials offers to load Alpaca's instrument universe (the US equities and
ETFs it lists, about 14,400) as a background job that takes a few seconds.
After that, the **Instrument universe** column on **Broker connections** shows its state
(○ Not loaded, ◐ Loading, ● Loaded, ◑ Partial, ✕ Failed) with **Load**, **Reload**,
**Load again** or **Retry**. You can load only through the connection that `ALPACA_ENV`
names. **Jobs** in the top bar has each load's progress and log.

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

While an Alpaca connection is registered, the OMS reads US stock prices with its keys. It
uses the live connection's keys if there is one, otherwise the paper keys. Both see the
same data.

| | Basic | Algo Trader Plus |
|---|---|---|
| Live quotes (SIP, the consolidated tape) | refused by Alpaca | yes |
| Closes (SIP daily bar) | yes | yes |
| Bars 1m, 1h, 1D (SIP history) | yes, up to 15 minutes ago | yes |

Alpaca's free IEX feed prices a single exchange instead of the whole US market, so the OMS
never uses it. On Basic, the Data feeds board shows the Alpaca chip as **down** with
Alpaca's reason, and the OMS keeps retrying (at most 30 seconds apart) in case the plan
changes. For live prices on Basic, rank another source (IBKR or Databento `EQUS.MINI`)
first. Alpaca allows one market-data stream per account, so another program streaming on
the same account can keep the OMS from getting the stream.

Alpaca relays the US stock venues (XNAS, XNYS, ARCX, XASE, BATS, IEXG, OTCM). It does not
price options; their prices come from another product, such as
[Databento OPRA](/integrations/databento/).

## Data plan

The OMS detects your plan (Basic or Algo Trader Plus) when you **Save** or **Test** the
credential, and again at startup and once a day.

The drawer's **Data plan** section shows it, with a **Re-check** button, and lets you choose **Auto
(detect)** or set a plan by hand. A plan set by hand still shows what was last detected
beneath it. Clearing the credential forgets the detected plan. See
[Market data](/concepts/market-data/#data-plans).

## Trading on Alpaca

Before a portfolio can trade on Alpaca, an admin has to grant it the Alpaca connection
under **Portfolios → Venues**. See [Grants](/configuration/login/#grants).

## Limits

- There are no live prices on Basic, because Alpaca refuses SIP quotes to that plan.
  Closes, Day P&L and charts still work.
- Alpaca doesn't price options here. Their prices come from another OPRA data product.
- A handful of Alpaca assets on exchanges the OMS has no venue code for (for example
  `TXSE`) are skipped during sync, with a warning naming them.
- Market `day` orders placed outside US market hours wait at Alpaca for the open, and show
  `routed` until then.
- Alpaca charges no commission, so the OMS books no fee. See [Fees](/concepts/fees/).
