-- A block order's split plan, and the fee shares booked to each child.
CREATE TABLE allocation_plan (
    order_id     UUID PRIMARY KEY REFERENCES order_state(order_id),
    mode         TEXT NOT NULL CHECK (mode IN ('fixed', 'percent', 'weight')),
    status       TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'done', 'failed')),
    reason       TEXT,
    created_by   UUID,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    allocated_at TIMESTAMPTZ
);
-- The sweep finds pending plans.
CREATE INDEX allocation_plan_pending ON allocation_plan (created_at) WHERE status = 'pending';

CREATE TABLE allocation_plan_leg (
    order_id     UUID NOT NULL REFERENCES allocation_plan(order_id) ON DELETE CASCADE,
    portfolio_id UUID NOT NULL REFERENCES portfolio(id),
    weight       NUMERIC NOT NULL CHECK (weight > 0),
    residual     BOOLEAN NOT NULL DEFAULT false,
    position     INTEGER NOT NULL,
    PRIMARY KEY (order_id, portfolio_id),
    UNIQUE (order_id, position)
);
-- One residual leg per plan.
CREATE UNIQUE INDEX allocation_plan_leg_residual ON allocation_plan_leg (order_id) WHERE residual;
-- The kill query finds the plans of a portfolio.
CREATE INDEX allocation_plan_leg_portfolio ON allocation_plan_leg (portfolio_id);

CREATE TABLE allocation_fee (
    order_id          UUID NOT NULL,
    fee_id            TEXT NOT NULL,
    to_portfolio_id   UUID NOT NULL REFERENCES portfolio(id),
    from_portfolio_id UUID NOT NULL REFERENCES portfolio(id),
    instrument_id     TEXT NOT NULL,
    amount            NUMERIC NOT NULL,
    currency          TEXT NOT NULL,
    created_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (order_id, fee_id, to_portfolio_id),
    FOREIGN KEY (order_id, fee_id) REFERENCES order_fee(order_id, fee_id)
);
CREATE INDEX allocation_fee_to_portfolio ON allocation_fee (to_portfolio_id);
