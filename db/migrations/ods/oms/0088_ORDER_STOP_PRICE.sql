-- Trigger price of a stop or stop-limit order. NULL for market and limit.
ALTER TABLE order_state ADD COLUMN stop_price NUMERIC CHECK (stop_price IS NULL OR stop_price > 0);
