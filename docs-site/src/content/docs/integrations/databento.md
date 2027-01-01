---
title: Databento
description: Live US options and US stock prices from Databento's OPRA and EQUS.MINI datasets.
---

Databento gives the OMS live prices for US equity options (OPRA) and US stocks
(`EQUS.MINI`), so those positions are marked to market and show unrealized P&L. It only
supplies prices. You can't trade through it.

## What it covers

For options, the OMS streams the consolidated top of book (NBBO) across the US options
exchanges, using Databento's `cmbp-1` schema. It subscribes to the contracts it currently
needs, such as held positions, open orders, contracts someone is looking at and
watchlists, and adds new ones during the session.

You need a Databento account with live OPRA access, which is a paid subscription.

Databento is one of the data products for the OPRA venue. You set its rank against the
others on the Data feeds board (see [Market data](/concepts/market-data/)). An option's
official close from Databento is the last trade of the day (`ohlcv-1d`). It also supplies
1m, 1h and 1D bars.

## US stocks (EQUS.MINI)

For stocks and ETFs listed on XNAS, XNYS, ARCX, XASE, BATS and IEXG, the OMS gets:

- live quotes: the consolidated top of book across US exchanges (`EQUS.MINI`, `mbp-1`)
- closes: the official consolidated close from `EQUS.SUMMARY` (`ohlcv-1d`), shown on the
  board under `EQUS.MINI`
- bars: 1m, 1h and 1D from `EQUS.MINI`

The same API key runs both OPRA and `EQUS.MINI`. If the key lacks access to one of them,
only that feed fails, and its chip shows **down** with Databento's reason.

## Other Databento datasets

Databento sells many other datasets, mostly one per venue. The Data feeds board lists them
on the venue rows they cover, so you can see what is available. Only OPRA and `EQUS.MINI`
are streamed today. The others show **not set up** ("Listed only"), or **different
market** for a single US exchange's book.

| Venue rows | Dataset | What it prices |
|---|---|---|
| XCME, XCBT, XNYM, XCEC (CME Group) | `GLBX.MDP3` | the venue's data |
| XEUR (Eurex) | `XEUR.EOBI` | the venue's data |
| XEEE (EEX) | `XEEE.EOBI` | the venue's data |
| IFEU, IFLL, IFUS, NDEX (ICE) | `IFEU.IMPACT`, `IFLL.IMPACT`, `IFUS.IMPACT`, `NDEX.IMPACT` | the venue's data |
| XCBF (Cboe futures) | `XCBF.PITCH` | the venue's data |
| US stocks (XNAS, XNYS, ARCX, XASE, BATS, IEXG) | `EQUS.MINI` (streamed), `EQUS.SUMMARY` (listed; its closes are used under `EQUS.MINI`) | consolidated across US exchanges |
| One US exchange each (XNAS, XNYS, ARCX, Cboe, IEX, MEMX, …) | `XNAS.ITCH`, `XNAS.BASIC`, `XNYS.PILLAR`, `ARCX.PILLAR`, `BATS.PITCH`, … | one exchange's book, never used for a US listing's price |

## Credentials

Databento needs one API key. Enter it in the Admin Panel under **Connectivity → Data feeds → databento-opra →
Credentials** (**Test**, then **Save**). Saving applies it to the running server. To reload
all stored credentials by hand, run:

```sh
# the host token is the file host-token next to your oms.toml (default ~/.config/oms/host-token);
# the server accepts it from this machine only
curl -s -X POST localhost:3001/admin/connections/reload \
  -H "Authorization: Bearer $(cat ~/.config/oms/host-token)"
```

`databento-opra` should report `Registered`. The connection keeps that name; it runs the
`EQUS.MINI` feed too.
