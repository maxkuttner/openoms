-- Account risk: portfolio-wide trading state, limits, principal halts and an
-- audit log of kills, resumes and limit trips.
-- state_scope tells who set a non-ACTIVE state and who may lift it.

ALTER TABLE portfolio
    ADD COLUMN trading_state TEXT NOT NULL DEFAULT 'ACTIVE',
    ADD COLUMN state_scope   TEXT,
    ADD CONSTRAINT portfolio_trading_state_check
        CHECK (trading_state IN ('ACTIVE', 'REDUCING', 'HALTED')),
    ADD CONSTRAINT portfolio_state_scope_check
        CHECK (state_scope IS NULL OR state_scope IN ('limit', 'manual', 'pm', 'admin')),
    ADD CONSTRAINT portfolio_active_has_no_scope_check
        CHECK (trading_state <> 'ACTIVE' OR state_scope IS NULL);

-- Money limits are in the portfolio base currency. NULL means not set.
CREATE TABLE portfolio_limit (
    portfolio_id       UUID PRIMARY KEY REFERENCES portfolio(id),
    max_daily_loss     NUMERIC,
    max_gross_exposure NUMERIC,
    max_net_exposure   NUMERIC,
    max_open_orders    INTEGER,
    breach_action      TEXT NOT NULL DEFAULT 'REDUCING',
    loss_waived_on     DATE,
    created_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    CHECK (breach_action IN ('REDUCING', 'HALTED')),
    CHECK (max_daily_loss     IS NULL OR max_daily_loss     > 0),
    CHECK (max_gross_exposure IS NULL OR max_gross_exposure > 0),
    CHECK (max_net_exposure   IS NULL OR max_net_exposure   > 0),
    CHECK (max_open_orders    IS NULL OR max_open_orders    > 0)
);

-- A halted principal cannot send orders.
CREATE TABLE principal_halt (
    principal_id UUID PRIMARY KEY REFERENCES principal(id),
    halted_by    UUID,
    halted_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- No foreign keys on purpose: the log must outlive the rows it names.
CREATE TABLE risk_event (
    id                  UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    at                  TIMESTAMPTZ NOT NULL DEFAULT now(),
    actor_principal_id  UUID,
    action              TEXT NOT NULL CHECK (action IN ('kill', 'resume', 'limit_trip')),
    scope               TEXT NOT NULL,
    portfolio_id        UUID,
    target_principal_id UUID,
    flatten             BOOLEAN NOT NULL DEFAULT false,
    cancelled           INT NOT NULL DEFAULT 0,
    detail              TEXT
);

CREATE INDEX risk_event_at ON risk_event (at DESC);
