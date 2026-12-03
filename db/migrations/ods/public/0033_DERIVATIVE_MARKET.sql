-- Derivatives markets as reference data: which market lists options or futures,
-- on which underlyings, and how its contracts are identified. The Trade screen
-- uses these rows to decide which tabs an instrument gets.
--
--   * derivative_market  — one row per (venue, kind). underlying_venues NULL = any.
--                          own_roots = the market lists contracts on its own futures roots.
--   * derivative_listing — what we learned when a tab was opened for an underlying:
--                          ready, not_listed (no contracts) or failed (with the error).
--
-- Futures markets are not seeded here: future_root is filled by seed scripts after
-- migrations on a fresh install, so the application derives them from future_root.

CREATE TABLE derivative_market (
    venue                    TEXT NOT NULL REFERENCES venue(code),
    kind                     TEXT NOT NULL CHECK (kind IN ('options','futures')),
    label                    TEXT NOT NULL,
    underlying_asset_classes TEXT[] NOT NULL,
    underlying_venues        TEXT[],
    own_roots                BOOLEAN NOT NULL DEFAULT false,
    identity_scheme          TEXT NOT NULL CHECK (identity_scheme IN ('occ','exchange')),
    default_multiplier       NUMERIC,
    exercise_style           TEXT,
    settlement               TEXT,
    PRIMARY KEY (venue, kind)
);

COMMENT ON TABLE derivative_market IS 'Markets that list options or futures, and which underlyings they cover.';

CREATE TABLE derivative_listing (
    underlying_id BIGINT NOT NULL REFERENCES public.instrument(id) ON DELETE CASCADE,
    venue         TEXT NOT NULL,
    kind          TEXT NOT NULL,
    status        TEXT NOT NULL CHECK (status IN ('ready','not_listed','failed')),
    product       TEXT,
    error         TEXT,
    checked_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (underlying_id, venue, kind)
);

COMMENT ON TABLE derivative_listing IS 'Per underlying and market: whether contracts were found, and from which product.';

-- OPRA is the consolidated US options market. The venue row exists on installs
-- seeded from the MIC registry; this covers the rest.
INSERT INTO venue (code, name, mic, status) VALUES ('OPRA', 'Options Price Reporting Authority', 'OPRA', 'ACTIVE')
ON CONFLICT (code) DO NOTHING;

INSERT INTO derivative_market
    (venue, kind, label, underlying_asset_classes, underlying_venues, own_roots,
     identity_scheme, default_multiplier, exercise_style, settlement)
VALUES
    ('OPRA', 'options', 'US listed options', '{EQUITY,INDEX}',
     '{XNAS,XNYS,ARCX,XASE,BATS,IEXG}', false, 'occ', 100, 'AMERICAN', 'PHYSICAL')
ON CONFLICT (venue, kind) DO NOTHING;
