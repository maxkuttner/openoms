-- Funding payments on perpetual positions, as the venue reports them.
-- One row per payment of a venue account; `amount` uses the fee sign
-- (positive: the account paid, negative: it received).
CREATE TABLE funding_payment (
    id                     UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    broker_connection_code TEXT NOT NULL,
    account_id             UUID NOT NULL REFERENCES account(id),
    funding_id             TEXT NOT NULL,
    instrument_id          TEXT NOT NULL,
    paid_at                TIMESTAMPTZ NOT NULL,
    amount                 NUMERIC NOT NULL,
    currency               TEXT NOT NULL,
    rate                   NUMERIC,
    venue_position         NUMERIC,
    created_at             TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (broker_connection_code, account_id, funding_id)
);
CREATE INDEX funding_payment_paid_at ON funding_payment (broker_connection_code, account_id, paid_at);

-- The part of a payment each portfolio carries: pro rata to the portfolios'
-- positions in the instrument at `paid_at`. A payment with no holder has no share.
CREATE TABLE funding_share (
    funding_payment_id UUID NOT NULL REFERENCES funding_payment(id) ON DELETE CASCADE,
    portfolio_id       UUID NOT NULL REFERENCES portfolio(id),
    instrument_id      TEXT NOT NULL,
    amount             NUMERIC NOT NULL,
    PRIMARY KEY (funding_payment_id, portfolio_id)
);
CREATE INDEX funding_share_portfolio ON funding_share (portfolio_id, instrument_id);
