---
title: Databento
description: Live US options and US stock prices from Databento's OPRA and EQUS.MINI datasets.
---

Databento gives the OMS live prices for US equity options (OPRA) and US stocks
(`EQUS.MINI`), so those positions are marked to market and show unrealized P&L. It is a
**price source only**.

## What it covers

- The consolidated top of book (NBBO) across the US options exchanges — Databento's
  `cmbp-1` schema.
- Only the contracts you hold: the OMS subscribes to held option positions and adds
  newly opened ones mid-session.

You need a Databento account with live OPRA access, which is a paid subscription.

Databento is one data product for the OPRA venue; its order against others is set on the
Data feeds board (see [Market data](/concepts/market-data/)). For options, its official
close is the last trade of the day (`ohlcv-1d`).

## US stocks (EQUS.MINI)

- Live: the consolidated top of book across US exchanges (`EQUS.MINI`, `mbp-1`) for the
  stocks you hold on XNAS, XNYS, ARCX, XASE, BATS and IEXG.
- Closes: the official consolidated close from `EQUS.SUMMARY` (`ohlcv-1d`), shown on the
  board under `EQUS.MINI`.
- Bars: 1m, 1h and 1D from `EQUS.MINI`.

The same API key runs both OPRA and `EQUS.MINI`. If the key lacks access to one of them, only that
feed fails. Its chip shows **down** with Databento's reason.

## Other Databento datasets

Databento sells one dataset per venue. The Data feeds board lists each one on the venue
rows it covers, so you can see what is available. Only OPRA and `EQUS.MINI` are streamed
today; the others show **not set up** ("Listed only").

| Venue rows | Dataset | On the board |
|---|---|---|
| XCME, XCBT, XNYM, XCEC (CME Group) | `GLBX.MDP3` | the venue's data |
| XEUR (Eurex) | `XEUR.EOBI` | the venue's data |
| XEEE (EEX) | `XEEE.EOBI` | the venue's data |
| IFEU, IFLL, IFUS, NDEX (ICE) | `IFEU.IMPACT`, `IFLL.IMPACT`, `IFUS.IMPACT`, `NDEX.IMPACT` | the venue's data |
| XCBF (Cboe futures) | `XCBF.PITCH` | the venue's data |
| US stocks (XNAS, XNYS, ARCX, XASE, BATS, IEXG) | `EQUS.MINI` (streamed), `EQUS.SUMMARY` (listed; its closes are used under `EQUS.MINI`) | consolidated across US exchanges |
| One US exchange each (XNAS, XNYS, ARCX, Cboe, IEX, MEMX, …) | `XNAS.ITCH`, `XNAS.BASIC`, `XNYS.PILLAR`, `ARCX.PILLAR`, `BATS.PITCH`, … | **different market**: one exchange's book, never used for a US listing's price |

## Credentials

One API key. Enter it in the Admin Panel under **Connectivity → Data feeds → databento-opra →
Credentials** (**Test**, then **Save**), then reload:

```sh
# the host token is the file host-token next to your oms.toml (default ~/.config/oms/host-token);
# the server accepts it from this machine only
curl -s -X POST localhost:3001/admin/connections/reload \
  -H "Authorization: Bearer $(cat ~/.config/oms/host-token)"
```

`databento-opra` should report `Registered`. The connection keeps that name; it runs the
`EQUS.MINI` feed too.
