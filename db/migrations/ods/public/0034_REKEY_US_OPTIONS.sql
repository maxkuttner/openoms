-- One instrument per US-listed option: venue OPRA, symbol = OCC symbol.
--
-- Brokers used to store options under their own venue and spelling (IBKR as
-- `AAPL  261218C00200000` on XNAS, Alpaca as `AAPL261218C00200000` on OPRA), so
-- one contract could have two instrument rows. The contract store now keys every
-- contract by (market venue, canonical symbol); this moves the existing rows to
-- that key and merges rows that land on the same one.
--
-- Which options: instrument_class OPTION with a complete derivative row
-- (right, strike, expiry, underlying) that is already on OPRA, or whose own venue
-- or underlying's venue is one OPRA covers (derivative_market.underlying_venues).
-- Anything else (e.g. an option on a London stock) is left alone.
--
-- Merging keeps the lower id. Every table holding an instrument id is repointed
-- from the higher id to the kept one; where a table has a unique key that
-- includes the instrument id and a lower id of the same contract already has
-- that key, the higher id's row is dropped instead. Positions are a projection
-- of orders, allocations and reported fills (all repointed), so a position
-- rebuild restores any quantity dropped here.
--
-- Idempotent: a second run finds every option on its key and changes nothing.

-- 1. The options to re-key, their OCC symbol, and the id each one merges into.
CREATE TEMP TABLE option_rekey AS
WITH us_option AS (
    SELECT i.id,
           -- OCC: root (no dots or spaces) + YYMMDD + C/P + strike x 1000 in 8 digits.
           replace(replace(COALESCE(d.underlying_symbol, u.symbol), '.', ''), ' ', '')
             || to_char(d.expiry_date, 'YYMMDD')
             || CASE d.option_kind WHEN 'CALL' THEN 'C' ELSE 'P' END
             || lpad(round(d.strike_price * 1000)::bigint::text, 8, '0') AS occ
      FROM instrument i
      JOIN instrument_derivative d ON d.instrument_id = i.id
      LEFT JOIN instrument u ON u.id = d.underlying_id
     WHERE i.instrument_class = 'OPTION'
       AND d.option_kind IN ('CALL', 'PUT')
       AND d.strike_price IS NOT NULL
       AND d.expiry_date IS NOT NULL
       AND COALESCE(d.underlying_symbol, u.symbol) IS NOT NULL
       AND (i.venue = 'OPRA'
            OR EXISTS (SELECT 1 FROM derivative_market m
                        WHERE m.venue = 'OPRA' AND m.kind = 'options'
                          AND (i.venue = ANY (m.underlying_venues) OR u.venue = ANY (m.underlying_venues))))
)
SELECT id, occ, min(id) OVER (PARTITION BY occ) AS keep_id
  FROM us_option;

-- 2. Repoint the rows of every id that merges away (id <> keep_id).
--
-- For a table with a unique key on the instrument, the pattern is: drop the
-- merged-away row when a lower id of the same contract (the kept one first of
-- all) already has a row with the same key, then move what is left.

-- broker_instrument: unique (instrument_id, broker_code).
DELETE FROM broker_instrument b
 USING option_rekey r
 WHERE b.instrument_id = r.id AND r.id <> r.keep_id
   AND EXISTS (SELECT 1 FROM broker_instrument o JOIN option_rekey ro ON o.instrument_id = ro.id
                WHERE ro.keep_id = r.keep_id AND ro.id < r.id AND o.broker_code = b.broker_code);
UPDATE broker_instrument b SET instrument_id = r.keep_id, updated_at = now()
  FROM option_rekey r
 WHERE b.instrument_id = r.id AND r.id <> r.keep_id;

-- The oms tables exist only once the oms migrations have run; on a fresh
-- install they run after this file and there is nothing to repoint.
--
-- The search path gains oms for the rest of this transaction: the position
-- trigger (oms.position_enqueue_outbox) names its outbox table unqualified.
SET LOCAL search_path TO public, oms;

DO $$
BEGIN
    IF to_regclass('oms.position') IS NULL THEN
        RETURN;
    END IF;

    -- position: unique (portfolio_id, instrument_id); instrument_id is text.
    DELETE FROM oms.position p
     USING option_rekey r
     WHERE p.instrument_id = r.id::text AND r.id <> r.keep_id
       AND EXISTS (SELECT 1 FROM oms.position o JOIN option_rekey ro ON o.instrument_id = ro.id::text
                    WHERE ro.keep_id = r.keep_id AND ro.id < r.id AND o.portfolio_id = p.portfolio_id);
    UPDATE oms.position p SET instrument_id = r.keep_id::text
      FROM option_rekey r
     WHERE p.instrument_id = r.id::text AND r.id <> r.keep_id;

    -- risk_limits: unique (portfolio_id, instrument_id); text.
    DELETE FROM oms.risk_limits l
     USING option_rekey r
     WHERE l.instrument_id = r.id::text AND r.id <> r.keep_id
       AND EXISTS (SELECT 1 FROM oms.risk_limits o JOIN option_rekey ro ON o.instrument_id = ro.id::text
                    WHERE ro.keep_id = r.keep_id AND ro.id < r.id AND o.portfolio_id = l.portfolio_id);
    UPDATE oms.risk_limits l SET instrument_id = r.keep_id::text
      FROM option_rekey r
     WHERE l.instrument_id = r.id::text AND r.id <> r.keep_id;

    -- watchlist_item: unique (principal_id, instrument_id); text.
    DELETE FROM oms.watchlist_item w
     USING option_rekey r
     WHERE w.instrument_id = r.id::text AND r.id <> r.keep_id
       AND EXISTS (SELECT 1 FROM oms.watchlist_item o JOIN option_rekey ro ON o.instrument_id = ro.id::text
                    WHERE ro.keep_id = r.keep_id AND ro.id < r.id AND o.principal_id = w.principal_id);
    UPDATE oms.watchlist_item w SET instrument_id = r.keep_id::text
      FROM option_rekey r
     WHERE w.instrument_id = r.id::text AND r.id <> r.keep_id;

    -- daily_close: unique (instrument_id, session_date).
    DELETE FROM oms.daily_close c
     USING option_rekey r
     WHERE c.instrument_id = r.id AND r.id <> r.keep_id
       AND EXISTS (SELECT 1 FROM oms.daily_close o JOIN option_rekey ro ON o.instrument_id = ro.id
                    WHERE ro.keep_id = r.keep_id AND ro.id < r.id AND o.session_date = c.session_date);
    UPDATE oms.daily_close c SET instrument_id = r.keep_id
      FROM option_rekey r
     WHERE c.instrument_id = r.id AND r.id <> r.keep_id;

    -- market_bar: unique (instrument_id, tier, open_time).
    DELETE FROM oms.market_bar b
     USING option_rekey r
     WHERE b.instrument_id = r.id AND r.id <> r.keep_id
       AND EXISTS (SELECT 1 FROM oms.market_bar o JOIN option_rekey ro ON o.instrument_id = ro.id
                    WHERE ro.keep_id = r.keep_id AND ro.id < r.id
                      AND o.tier = b.tier AND o.open_time = b.open_time);
    UPDATE oms.market_bar b SET instrument_id = r.keep_id
      FROM option_rekey r
     WHERE b.instrument_id = r.id AND r.id <> r.keep_id;

    -- Tables without a unique key on the instrument: just move the rows.
    UPDATE oms.order_state t SET instrument_id = r.keep_id::text
      FROM option_rekey r WHERE t.instrument_id = r.id::text AND r.id <> r.keep_id;
    UPDATE oms.allocation t SET instrument_id = r.keep_id::text
      FROM option_rekey r WHERE t.instrument_id = r.id::text AND r.id <> r.keep_id;
    UPDATE oms.order_fee t SET instrument_id = r.keep_id::text
      FROM option_rekey r WHERE t.instrument_id = r.id::text AND r.id <> r.keep_id;
    UPDATE oms.kafka_position_outbox t SET instrument_id = r.keep_id::text
      FROM option_rekey r WHERE t.instrument_id = r.id::text AND r.id <> r.keep_id;
    UPDATE oms.reported_fill t SET instrument_id = r.keep_id
      FROM option_rekey r WHERE t.instrument_id = r.id AND r.id <> r.keep_id;
    UPDATE oms.alert t SET instrument_id = r.keep_id
      FROM option_rekey r WHERE t.instrument_id = r.id AND r.id <> r.keep_id;
    UPDATE oms.market_bar_fetch t SET instrument_id = r.keep_id
      FROM option_rekey r WHERE t.instrument_id = r.id AND r.id <> r.keep_id;
END
$$;

-- 3. Drop the merged-away instruments (their derivative rows cascade).
DELETE FROM instrument i
 USING option_rekey r
 WHERE i.id = r.id AND r.id <> r.keep_id;

-- 4. Move each kept option to its key. Skipped if some other row already holds
--    that key (it cannot be merged safely); that option keeps its old key.
UPDATE instrument i SET venue = 'OPRA', symbol = r.occ, updated_at = now()
  FROM option_rekey r
 WHERE i.id = r.id AND r.id = r.keep_id
   AND (i.venue, i.symbol) IS DISTINCT FROM ('OPRA', r.occ)
   AND NOT EXISTS (SELECT 1 FROM instrument o WHERE o.venue = 'OPRA' AND o.symbol = r.occ AND o.id <> i.id);

DROP TABLE option_rekey;
