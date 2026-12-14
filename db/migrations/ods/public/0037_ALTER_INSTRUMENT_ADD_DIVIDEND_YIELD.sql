-- The continuous dividend yield the option model uses for options on this
-- instrument (0.013 = 1.3 % a year). 0 when nobody has set it.
ALTER TABLE instrument
    ADD COLUMN dividend_yield NUMERIC NOT NULL DEFAULT 0
        CHECK (dividend_yield >= 0 AND dividend_yield < 1);
