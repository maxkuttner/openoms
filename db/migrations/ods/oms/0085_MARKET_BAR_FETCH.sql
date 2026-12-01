-- Bar history fetches that came back: the bucket range [range_from, range_to)
-- of one tier that `product` was asked for and answered (with bars or none).
-- A range with no stored bars and no covering fetch is a gap; one that was
-- fetched and came back empty (a holiday, an illiquid listing, outside regular
-- hours) is not asked for again. Errored fetches and the still-open bucket are
-- never recorded. Open times as in market_bar (1d: session date 00:00 UTC).

CREATE TABLE market_bar_fetch (
    instrument_id BIGINT      NOT NULL REFERENCES public.instrument(id) ON DELETE CASCADE,
    tier          TEXT        NOT NULL CHECK (tier IN ('1m', '1h', '1d')),
    range_from    TIMESTAMPTZ NOT NULL,
    range_to      TIMESTAMPTZ NOT NULL CHECK (range_to > range_from),
    product       TEXT        NOT NULL,
    fetched_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX market_bar_fetch_instrument_tier ON market_bar_fetch (instrument_id, tier);
