-- Implied volatilities that the option IV sweep observed: one row per contract
-- per sweep. The term structure and the volatility surface are drawn from the
-- latest row of each contract. Computed from the venue's quotes, so it stays in
-- this database (market data licences: never shared or published).
--   price_from — the option price the IV was solved from: 'mid', else 'last'.
--   spot       — the underlying's price used, mid else last.
--   delayed    — the option's quote was delayed.

CREATE TABLE option_iv_point (
    instrument_id BIGINT           NOT NULL REFERENCES public.instrument(id) ON DELETE CASCADE,
    observed_at   TIMESTAMPTZ      NOT NULL,
    underlying_id BIGINT           NOT NULL REFERENCES public.instrument(id) ON DELETE CASCADE,
    venue         TEXT             NOT NULL,
    expiry_date   DATE             NOT NULL,
    expires_at    TIMESTAMPTZ      NOT NULL,
    strike        NUMERIC          NOT NULL,
    option_kind   TEXT             NOT NULL CHECK (option_kind IN ('CALL', 'PUT')),
    iv            DOUBLE PRECISION NOT NULL CHECK (iv > 0),
    price_from    TEXT             NOT NULL CHECK (price_from IN ('mid', 'last')),
    spot          DOUBLE PRECISION NOT NULL CHECK (spot > 0),
    delayed       BOOLEAN          NOT NULL DEFAULT false,
    PRIMARY KEY (instrument_id, observed_at)
);

CREATE INDEX idx_option_iv_point_underlying ON option_iv_point (underlying_id, venue, observed_at DESC);

COMMENT ON TABLE option_iv_point IS
    'Option IVs from the IV sweep, per contract and sweep; kept 30 days.';
