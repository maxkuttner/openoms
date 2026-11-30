---
title: Databento / OPRA
description: Live US options prices from Databento's OPRA feed, to mark option positions.
---

Databento's OPRA feed gives the OMS live prices for US equity options, so option
positions are marked to market and show unrealized P&L. It is a **price source only**.

## What it covers

- The consolidated top of book (NBBO) across the US options exchanges — Databento's
  `cmbp-1` schema.
- Only the contracts you hold: the OMS subscribes to held option positions and adds
  newly opened ones mid-session.

You need a Databento account with live OPRA access, which is a paid subscription.

Databento is one data product for the OPRA venue; its order against others is set on the
Data feeds board (see [Market data](/concepts/market-data/)). For options, its official
close is the last trade of the day (`ohlcv-1d`).

## Other Databento datasets

Databento sells one dataset per venue. The Data feeds board lists each one on the venue
rows it covers, so you can see what is available, but only OPRA is streamed today; the
others show **not set up** ("Listed only").

| Venue rows | Dataset | On the board |
|---|---|---|
| XCME, XCBT, XNYM, XCEC (CME Group) | `GLBX.MDP3` | the venue's data |
| XEUR (Eurex) | `XEUR.EOBI` | the venue's data |
| XEEE (EEX) | `XEEE.EOBI` | the venue's data |
| IFEU, IFLL, IFUS, NDEX (ICE) | `IFEU.IMPACT`, `IFLL.IMPACT`, `IFUS.IMPACT`, `NDEX.IMPACT` | the venue's data |
| XCBF (Cboe futures) | `XCBF.PITCH` | the venue's data |
| US stocks (XNAS, XNYS, ARCX, XASE, BATS, IEXG) | `EQUS.MINI`, `EQUS.SUMMARY` | consolidated across US exchanges |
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

`databento-opra` should report `Registered`.
