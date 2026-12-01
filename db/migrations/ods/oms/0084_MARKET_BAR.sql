-- Stored OHLCV bars per listing, in three tiers: 1m (kept 30 days), 1h (kept
-- 1 year) and 1d (kept indefinitely); every other chart size derives from
-- these. 1d bars key on the venue's session date at 00:00 UTC. A `venue` bar
-- replaces a `built` one for the same key, never the reverse. `product` is the
-- market-data product that supplied the bar.

CREATE TABLE market_bar (
    instrument_id BIGINT           NOT NULL REFERENCES public.instrument(id) ON DELETE CASCADE,
    tier          TEXT             NOT NULL CHECK (tier IN ('1m', '1h', '1d')),
    open_time     TIMESTAMPTZ      NOT NULL,
    open          DOUBLE PRECISION NOT NULL,
    high          DOUBLE PRECISION NOT NULL,
    low           DOUBLE PRECISION NOT NULL,
    close         DOUBLE PRECISION NOT NULL,
    volume        DOUBLE PRECISION NULL,
    origin        TEXT             NOT NULL CHECK (origin IN ('venue', 'built')),
    product       TEXT             NOT NULL,
    updated_at    TIMESTAMPTZ      NOT NULL DEFAULT now(),
    PRIMARY KEY (instrument_id, tier, open_time)
);

-- the retention prune scans by tier and age across all listings
CREATE INDEX market_bar_tier_open_time ON market_bar (tier, open_time);
