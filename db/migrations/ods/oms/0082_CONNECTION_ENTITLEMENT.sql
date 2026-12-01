-- Data plans: what market data each broker connection is entitled to, per venue.
--
--   * broker_connection.data_plan — `auto` (detect and observe) or one of the
--                                   plan ids its connector declares (manual).
--   * connection_entitlement      — the evidence behind `auto`: one row per
--                                   connection, product, venue and source.
--                                   `detected` rows come from a connector's plan
--                                   check (replaced as a set on each check);
--                                   `observed` rows from what a running feed saw.

ALTER TABLE broker_connection ADD COLUMN data_plan TEXT NOT NULL DEFAULT 'auto';

CREATE TABLE connection_entitlement (
    connection_code TEXT        NOT NULL REFERENCES broker_connection(code) ON DELETE CASCADE,
    product         TEXT        NOT NULL,
    venue           TEXT        NOT NULL,
    level           TEXT        NOT NULL CHECK (level IN ('realtime', 'delayed', 'other_market', 'none')),
    source          TEXT        NOT NULL CHECK (source IN ('detected', 'observed')),
    plan            TEXT,
    reason          TEXT        NOT NULL,
    checked_at      TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (connection_code, product, venue, source)
);

COMMENT ON TABLE connection_entitlement IS
    'Detected and observed market-data entitlement per broker connection, product and venue.';
