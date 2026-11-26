-- Per-venue market-data sources and stored daily closes.
--
--   * venue_source — which products price a venue, in priority order. Replaces
--                    provider_feed_policy (ranked per instrument_class, per feed):
--                    the unit an operator reasons about is the venue, not the class.
--                    `product` names a data product (e.g. a connector's quote feed);
--                    lower rank wins, a disabled row is skipped.
--   * daily_close  — one official price per instrument per venue session, kept
--                    indefinitely. kind says what the number is: a futures
--                    `settlement`, a stock/option `official_close`, or a crypto
--                    `utc_close` (the 00:00 UTC daily candle).

DROP TABLE provider_feed_policy;

CREATE TABLE venue_source (
    venue   TEXT    NOT NULL,
    product TEXT    NOT NULL,
    rank    INT     NOT NULL,
    enabled BOOLEAN NOT NULL DEFAULT true,
    PRIMARY KEY (venue, product)
);

COMMENT ON TABLE venue_source IS
    'Market-data products that price a venue, in priority order (lower rank first).';

CREATE TABLE daily_close (
    instrument_id BIGINT      NOT NULL REFERENCES public.instrument(id) ON DELETE CASCADE,
    session_date  DATE        NOT NULL,
    price         NUMERIC     NOT NULL,
    kind          TEXT        NOT NULL CHECK (kind IN ('settlement', 'official_close', 'utc_close')),
    source        TEXT        NOT NULL,
    fetched_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (instrument_id, session_date)
);

COMMENT ON TABLE daily_close IS
    'Official close per instrument and venue session date; read by Day P&L.';
