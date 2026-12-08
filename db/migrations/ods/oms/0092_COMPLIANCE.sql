-- Pre-trade compliance: restricted list, portfolio rules, approval settings.

-- An instrument that nobody may open, or that only some groups may open.
CREATE TABLE restricted_instrument (
    instrument_id BIGINT PRIMARY KEY,
    mode          TEXT NOT NULL CHECK (mode IN ('BLOCK', 'ALLOW_GROUPS')),
    reason        TEXT,
    created_by    UUID,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE restricted_instrument_group (
    instrument_id BIGINT NOT NULL REFERENCES restricted_instrument(instrument_id) ON DELETE CASCADE,
    group_id      UUID   NOT NULL REFERENCES user_group(id) ON DELETE CASCADE,
    PRIMARY KEY (instrument_id, group_id)
);

-- A fixed set of rule kinds per portfolio. Only LONG_ONLY has no value.
CREATE TABLE portfolio_rule (
    portfolio_id UUID NOT NULL REFERENCES portfolio(id),
    kind         TEXT NOT NULL CHECK (kind IN ('NO_INSTRUMENT_CLASS', 'NO_ASSET_CLASS', 'LONG_ONLY')),
    value        TEXT,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    CHECK ((value IS NULL) = (kind = 'LONG_ONLY')),
    CHECK (kind <> 'NO_INSTRUMENT_CLASS' OR value IN
        ('SPOT','FUTURE','FORWARD','OPTION','SWAP','PERPETUAL','CFD','BOND','WARRANT')),
    CHECK (kind <> 'NO_ASSET_CLASS' OR value IN
        ('EQUITY','FX','COMMODITY','DEBT','INDEX','CRYPTO','ALTERNATIVE'))
);
CREATE UNIQUE INDEX uq_portfolio_rule ON portfolio_rule (portfolio_id, kind, COALESCE(value, ''));

-- Orders above the threshold wait for a second person.
CREATE TABLE portfolio_approval (
    portfolio_id         UUID PRIMARY KEY REFERENCES portfolio(id),
    threshold_notional   NUMERIC NOT NULL CHECK (threshold_notional > 0),
    expires_after_minutes INTEGER NOT NULL DEFAULT 1440 CHECK (expires_after_minutes > 0),
    updated_at           TIMESTAMPTZ NOT NULL DEFAULT now()
);

ALTER TABLE order_state
  ADD COLUMN approval_expires_at TIMESTAMPTZ,
  ADD COLUMN approval_reason     TEXT;

CREATE INDEX idx_order_state_pending ON order_state (portfolio_id) WHERE status = 'pending_approval';
