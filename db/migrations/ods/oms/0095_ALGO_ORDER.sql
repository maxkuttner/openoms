-- Execution algorithms: a parent order that sends child orders over a time window.
-- A child carries `contingency = 'algo'` and `parent_order_id` (0080).
ALTER TABLE order_state DROP CONSTRAINT IF EXISTS order_state_contingency_check;
ALTER TABLE order_state
  ADD CONSTRAINT order_state_contingency_check CHECK (contingency IN ('bracket', 'oco', 'algo'));

-- When a venue cancel was last requested for an algo child. A kill does not ask twice.
ALTER TABLE order_state ADD COLUMN IF NOT EXISTS cancel_requested_at TIMESTAMPTZ;

CREATE TABLE algo_order (
    order_id        UUID PRIMARY KEY REFERENCES order_state(order_id),
    kind            TEXT NOT NULL CHECK (kind IN ('twap', 'vwap', 'pov')),
    start_at        TIMESTAMPTZ NOT NULL,
    end_at          TIMESTAMPTZ NOT NULL CHECK (end_at > start_at),
    slice_secs      INTEGER NOT NULL DEFAULT 60 CHECK (slice_secs >= 10),
    participation   DOUBLE PRECISION CHECK (participation > 0 AND participation <= 0.5),
    complete_at_end BOOLEAN NOT NULL DEFAULT false,
    price_cap       NUMERIC CHECK (price_cap > 0),
    arrival_px      DOUBLE PRECISION NOT NULL CHECK (arrival_px > 0),
    arrival_at      TIMESTAMPTZ NOT NULL,
    curve_source    TEXT CHECK (curve_source IN ('history', 'default')),
    state           TEXT NOT NULL DEFAULT 'running'
                    CHECK (state IN ('pending_approval', 'running', 'done', 'ended', 'canceled')),
    reason          TEXT,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    CHECK ((kind = 'pov') = (participation IS NOT NULL))
);
-- The scheduler's sweep finds running algos.
CREATE INDEX algo_order_running ON algo_order (created_at) WHERE state = 'running';

-- One row per slice. The row is the claim: a slice goes out once.
CREATE TABLE algo_slice (
    order_id       UUID NOT NULL REFERENCES algo_order(order_id) ON DELETE CASCADE,
    seq            INTEGER NOT NULL CHECK (seq >= 1),
    due_at         TIMESTAMPTZ NOT NULL,
    qty            DOUBLE PRECISION NOT NULL CHECK (qty > 0),
    price          DOUBLE PRECISION CHECK (price > 0),
    child_order_id UUID NOT NULL UNIQUE,
    refused        TEXT,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (order_id, seq)
);
