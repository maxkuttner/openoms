-- Synthetic stops: held by the OMS as `armed` orders, trailing stops, and the arm time.
ALTER TABLE order_state
  ADD COLUMN synthetic     BOOLEAN NOT NULL DEFAULT false,
  ADD COLUMN trail_amount  NUMERIC CHECK (trail_amount  IS NULL OR trail_amount  > 0),
  ADD COLUMN trail_percent NUMERIC CHECK (trail_percent IS NULL OR (trail_percent > 0 AND trail_percent < 100)),
  ADD COLUMN trail_ref     NUMERIC,
  ADD COLUMN armed_at      TIMESTAMPTZ,
  ADD CONSTRAINT order_state_one_trail CHECK (trail_amount IS NULL OR trail_percent IS NULL);
CREATE INDEX idx_order_state_armed ON order_state(instrument_id) WHERE status = 'armed';
