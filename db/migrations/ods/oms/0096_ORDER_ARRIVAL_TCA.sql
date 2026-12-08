-- Post-trade: the market price when an order starts to work, and the stored TCA result per order.
-- NULL arrival_px: no fresh price at that time, or an order from before this migration.
ALTER TABLE order_state
  ADD COLUMN arrival_px NUMERIC CHECK (arrival_px IS NULL OR arrival_px > 0),
  ADD COLUMN arrival_at TIMESTAMPTZ;

-- One row per measured order. A row is written once, after the last fill.
CREATE TABLE order_tca (
    order_id             UUID PRIMARY KEY REFERENCES order_state(order_id),
    portfolio_id         UUID NOT NULL REFERENCES portfolio(id),
    instrument_id        TEXT NOT NULL,
    side                 TEXT NOT NULL,
    filled_qty           NUMERIC NOT NULL,
    avg_px               NUMERIC NOT NULL,
    notional             NUMERIC NOT NULL,
    currency             TEXT NOT NULL,
    arrival_px           NUMERIC,
    arrival_at           TIMESTAMPTZ,
    vwap_px              NUMERIC,
    vwap_from            TIMESTAMPTZ NOT NULL,
    vwap_to              TIMESTAMPTZ NOT NULL,
    vwap_bars            INTEGER NOT NULL DEFAULT 0,
    slippage_arrival_bps DOUBLE PRECISION,
    slippage_vwap_bps    DOUBLE PRECISION,
    arrival_reason       TEXT,
    vwap_reason          TEXT,
    computed_at          TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX order_tca_portfolio_to ON order_tca (portfolio_id, vwap_to);
CREATE INDEX order_tca_to ON order_tca (vwap_to);
