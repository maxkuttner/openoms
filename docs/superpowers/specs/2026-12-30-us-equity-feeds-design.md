# US equity prices from Alpaca and Databento (ERO-60, step 1)

## Why

USP 1 is many strategies on one broker account, each with its own book. A book needs prices. Today the only US stock price source is IBKR.

* A user who trades stocks on Alpaca without IBKR gets no marks, no Day P&L and no chart history.
* On the Data feeds board, Alpaca and the Databento US equity datasets show as "Listed only".

This step puts real feeds behind those entries. Choosing and ranking sources per venue is already built (Admin › Venue sources, mark router), and it stays as it is.

## Goals

* **Alpaca:** live quotes, official closes and bar history for US stocks, on the Alpaca keys already stored for the connection.
* **Databento:** live quotes and bar history from EQUS.MINI, and official closes from EQUS.SUMMARY, on the API key the OPRA feed already uses.
* Both sources ride the same three interfaces as every other source (`QuoteSource`, `CloseSource`, `BarSource`). Positions, P&L and charts never name a vendor.

## Non-goals

* Option quotes from Alpaca. Its OPRA feed stays out.
* The single-exchange Databento datasets (XNAS.ITCH and the others). They price one exchange, not the US market, so they stay listed only.
* A push endpoint for user-supplied feeds. The user dropped it on ERO-60.
* Landing page changes. Those are ERO-61.

## Approaches considered

1. **One generic "HTTP/WS vendor" module configured by data.** The protocols differ too much (Databento DBN, Alpaca JSON over WebSocket), so the config would only grow into code. Rejected.
2. **One module per vendor behind the existing traits (chosen).** This matches how OPRA, IBKR and the crypto feeds are built, so adding a vendor stays "one module plus one catalogue line".
3. **Pricing Basic-plan Alpaca users from IEX.** IEX is one exchange's book. It is not the consolidated price, so it would mark positions wrong. The board already labels IEX as a different market. Rejected.

## Design

### Alpaca (`connectors/alpaca/feed.rs`)

* **Quotes:** the stream `wss://stream.data.alpaca.markets/v2/sip`, quotes channel.
  * The NBBO bid and ask become a `Quote` with `source_code = "ALPACA"`.
  * The Alpaca symbol is the master symbol with a space changed to a dot (IBKR's `BRK B` becomes `BRK.B`).
* **No SIP subscription:** Alpaca answers with error 409. The session then fails with "Alpaca refused SIP (needs Algo Trader Plus): live prices come from another source". The board shows the source down with that reason. IEX is never used.
* **Closes:** the 1Day SIP bar from `GET /v2/stocks/{symbol}/bars` (`feed=sip`, `adjustment=raw`), dated by its New York session date.
  * Historical SIP data older than 15 minutes is open to Basic plans too.
  * So closes and history work without Algo Trader Plus.
* **Bars:** the same endpoint with `1Min`, `1Hour` and `1Day`, paged with `next_page_token`.
  * A Basic plan is refused the last 15 minutes. That answer is retried once with the end moved back 16 minutes.
* **Credentials:** `Alpaca::connect` stores the connection's key and secret in a process-wide slot, LIVE preferred over PAPER.
  * The feed reads the slot at the start of each session.
  * It runs as the connector's `ConnectionFeed` while any Alpaca connection is registered, the same way as IBKR.
* **Catalogue:** `ALPACA` becomes a broker relay with quotes, closes and all three bar tiers. The `alpaca("iex")` stand-in goes away.

### Databento (`md/equs.rs`)

* **Quotes:** live `EQUS.MINI`, schema `mbp-1` (consolidated top of book), `source_code = "DATABENTO_EQUS_MINI"`.
* **Closes:** `EQUS.SUMMARY` `ohlcv-1d` is the official consolidated close (Nasdaq NLS+ end of day). It is served under the `DATABENTO_EQUS_MINI` product, because the board ranks a product, not a dataset.
* **Bars:** `EQUS.MINI` `ohlcv-1m`, `ohlcv-1h` and `ohlcv-1d`.
* **Shared code:** the historical-API helpers now in `opra.rs` (URL, JSON-lines bar parsing, 422 classification) move to a shared module and take the dataset and product code as arguments.
* **Lifecycle:** `restart_databento_feed` starts the equity feed next to OPRA on the same key, and `stop_databento_feed` stops both.
* **Catalogue:** `DATABENTO_EQUS_MINI` gets quotes, closes and bars. `EQUS.SUMMARY` stays listed only.

### Coverage

* Both new feeds price `SPOT` / `EQUITY` listings on the US equity MICs.
* `feeds::all()` lists their symbology, so the board's counts and preflight see them.

### Migration

* The ALPACA and DATABENTO_EQUS_MINI rows on the US equity MICs were seeded disabled, because neither priced anything.
* Migration `0102` enables them. This is safe: the OMS has one user and no productive use yet.

### Docs

* New page "Market data sources": ranking, the Alpaca setup (plans) and the Databento setup.
* Updates to the Alpaca and Databento pages.

## Left to the builder

* Exact wording of log lines and board notes.
* Test fixtures (recorded JSON shapes from the public docs; no recorded market data in the repo).
