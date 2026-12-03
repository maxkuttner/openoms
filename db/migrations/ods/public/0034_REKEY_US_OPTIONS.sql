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
-- The OCC symbol is the row's own symbol when it already is one (spaces removed,
-- so IBKR's padded `SPXW  260918C…` counts): the option's root can differ from
-- its underlying (SPXW weeklies on SPX, adjusted AAPL1, minis), and those are
-- different contracts. Only a symbol in another form is rebuilt from the
-- underlying's symbol.
--
-- Merging keeps the lower id. Every table holding an instrument id is repointed
-- from the higher id to the kept one; where a table has a unique key that
-- includes the instrument id and a lower id of the same contract already has
-- that key, the higher id's row is dropped instead. Positions are different:
-- they are a projection of orders, allocations and reported fills (all
-- repointed), so a merged contract's positions are deleted and the server
-- rebuilds them at boot (positions::rebuild_missing).
--
-- Idempotent: a second run finds every option on its key and changes nothing.

-- 1. The options to re-key, their OCC symbol, and the id each one merges into.
CREATE TEMP TABLE option_rekey AS
WITH us_option AS (
    SELECT i.id,
           CASE
             -- Already an OCC symbol: root (1-6) + YYMMDD + C/P + strike x 1000 in 8 digits.
             WHEN replace(i.symbol, ' ', '') ~ '^[A-Z0-9]{1,6}[0-9]{6}[CP][0-9]{8}$'
               THEN replace(i.symbol, ' ', '')
             -- Otherwise build it, with the underlying's symbol (no dots or spaces) as root.
             ELSE replace(replace(COALESCE(d.underlying_symbol, u.symbol), '.', ''), ' ', '')
                    || to_char(d.expiry_date, 'YYMMDD')
                    || CASE d.option_kind WHEN 'CALL' THEN 'C' ELSE 'P' END
                    || lpad(round(d.strike_price * 1000)::bigint::text, 8, '0')
           END AS occ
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

-- broker_instrument: unique (instrument_id, broker_code). When both rows map the
-- same broker, the kept mapping first takes the other's native id if it has none
-- (routing needs it).
UPDATE broker_instrument k SET native_id = o.native_id, updated_at = now()
  FROM option_rekey r
  JOIN broker_instrument o ON o.instrument_id = r.id
 WHERE r.id <> r.keep_id
   AND k.instrument_id = r.keep_id AND k.broker_code = o.broker_code
   AND k.native_id IS NULL AND o.native_id IS NOT NULL;
DELETE FROM broker_instrument b
 USING option_rekey r
 WHERE b.instrument_id = r.id AND r.id <> r.keep_id
   AND EXISTS (SELECT 1 FROM broker_instrument o JOIN option_rekey ro ON o.instrument_id = ro.id
                WHERE ro.keep_id = r.keep_id AND ro.id < r.id AND o.broker_code = b.broker_code);
UPDATE broker_instrument b SET instrument_id = r.keep_id, updated_at = now()
  FROM option_rekey r
 WHERE b.instrument_id = r.id AND r.id <> r.keep_id;

-- The oms tables exist only once the oms migrations have run; on a fresh
-- install they run after this file and there is nothing to repoint. Each table
-- is checked on its own: an older install may have some oms tables and not
-- others (market_bar, alert, reported_fill came later than position).
--
-- The search path gains oms for the rest of this transaction: the position
-- trigger (oms.position_enqueue_outbox) names its outbox table unqualified.
SET LOCAL search_path TO public, oms;

DO $$
BEGIN
    -- position (instrument_id is text): a projection, so not merged here. Delete
    -- the merged-away ids' positions and the kept id's position in the same
    -- portfolios; boot rebuilds them from the repointed fills. The kept row goes
    -- first, while the merged-away rows still say which portfolios.
    IF to_regclass('oms.position') IS NOT NULL THEN
        DELETE FROM oms.position p
         USING option_rekey r
         WHERE p.instrument_id = r.keep_id::text AND r.id <> r.keep_id
           AND EXISTS (SELECT 1 FROM oms.position o
                        WHERE o.instrument_id = r.id::text AND o.portfolio_id = p.portfolio_id);
        DELETE FROM oms.position p
         USING option_rekey r
         WHERE p.instrument_id = r.id::text AND r.id <> r.keep_id;
    END IF;

    -- risk_limits: unique (portfolio_id, instrument_id); text.
    IF to_regclass('oms.risk_limits') IS NOT NULL THEN
        DELETE FROM oms.risk_limits l
         USING option_rekey r
         WHERE l.instrument_id = r.id::text AND r.id <> r.keep_id
           AND EXISTS (SELECT 1 FROM oms.risk_limits o JOIN option_rekey ro ON o.instrument_id = ro.id::text
                        WHERE ro.keep_id = r.keep_id AND ro.id < r.id AND o.portfolio_id = l.portfolio_id);
        UPDATE oms.risk_limits l SET instrument_id = r.keep_id::text
          FROM option_rekey r
         WHERE l.instrument_id = r.id::text AND r.id <> r.keep_id;
    END IF;

    -- watchlist_item: unique (principal_id, instrument_id); text.
    IF to_regclass('oms.watchlist_item') IS NOT NULL THEN
        DELETE FROM oms.watchlist_item w
         USING option_rekey r
         WHERE w.instrument_id = r.id::text AND r.id <> r.keep_id
           AND EXISTS (SELECT 1 FROM oms.watchlist_item o JOIN option_rekey ro ON o.instrument_id = ro.id::text
                        WHERE ro.keep_id = r.keep_id AND ro.id < r.id AND o.principal_id = w.principal_id);
        UPDATE oms.watchlist_item w SET instrument_id = r.keep_id::text
          FROM option_rekey r
         WHERE w.instrument_id = r.id::text AND r.id <> r.keep_id;
    END IF;

    -- daily_close: unique (instrument_id, session_date).
    IF to_regclass('oms.daily_close') IS NOT NULL THEN
        DELETE FROM oms.daily_close c
         USING option_rekey r
         WHERE c.instrument_id = r.id AND r.id <> r.keep_id
           AND EXISTS (SELECT 1 FROM oms.daily_close o JOIN option_rekey ro ON o.instrument_id = ro.id
                        WHERE ro.keep_id = r.keep_id AND ro.id < r.id AND o.session_date = c.session_date);
        UPDATE oms.daily_close c SET instrument_id = r.keep_id
          FROM option_rekey r
         WHERE c.instrument_id = r.id AND r.id <> r.keep_id;
    END IF;

    -- market_bar: unique (instrument_id, tier, open_time).
    IF to_regclass('oms.market_bar') IS NOT NULL THEN
        DELETE FROM oms.market_bar b
         USING option_rekey r
         WHERE b.instrument_id = r.id AND r.id <> r.keep_id
           AND EXISTS (SELECT 1 FROM oms.market_bar o JOIN option_rekey ro ON o.instrument_id = ro.id
                        WHERE ro.keep_id = r.keep_id AND ro.id < r.id
                          AND o.tier = b.tier AND o.open_time = b.open_time);
        UPDATE oms.market_bar b SET instrument_id = r.keep_id
          FROM option_rekey r
         WHERE b.instrument_id = r.id AND r.id <> r.keep_id;
    END IF;

    -- Tables without a unique key on the instrument: just move the rows.
    IF to_regclass('oms.order_state') IS NOT NULL THEN
        UPDATE oms.order_state t SET instrument_id = r.keep_id::text
          FROM option_rekey r WHERE t.instrument_id = r.id::text AND r.id <> r.keep_id;
    END IF;
    IF to_regclass('oms.allocation') IS NOT NULL THEN
        UPDATE oms.allocation t SET instrument_id = r.keep_id::text
          FROM option_rekey r WHERE t.instrument_id = r.id::text AND r.id <> r.keep_id;
    END IF;
    IF to_regclass('oms.order_fee') IS NOT NULL THEN
        UPDATE oms.order_fee t SET instrument_id = r.keep_id::text
          FROM option_rekey r WHERE t.instrument_id = r.id::text AND r.id <> r.keep_id;
    END IF;
    IF to_regclass('oms.kafka_position_outbox') IS NOT NULL THEN
        UPDATE oms.kafka_position_outbox t SET instrument_id = r.keep_id::text
          FROM option_rekey r WHERE t.instrument_id = r.id::text AND r.id <> r.keep_id;
    END IF;
    IF to_regclass('oms.reported_fill') IS NOT NULL THEN
        UPDATE oms.reported_fill t SET instrument_id = r.keep_id
          FROM option_rekey r WHERE t.instrument_id = r.id AND r.id <> r.keep_id;
    END IF;
    IF to_regclass('oms.alert') IS NOT NULL THEN
        UPDATE oms.alert t SET instrument_id = r.keep_id
          FROM option_rekey r WHERE t.instrument_id = r.id AND r.id <> r.keep_id;
    END IF;
    IF to_regclass('oms.market_bar_fetch') IS NOT NULL THEN
        UPDATE oms.market_bar_fetch t SET instrument_id = r.keep_id
          FROM option_rekey r WHERE t.instrument_id = r.id AND r.id <> r.keep_id;
    END IF;
END
$$;

-- 3. Drop the merged-away instruments (their derivative rows cascade).
DELETE FROM instrument i
 USING option_rekey r
 WHERE i.id = r.id AND r.id <> r.keep_id;

-- 4. Move each kept option to its key. Skipped if some other row already holds
--    that key (it cannot be merged safely); that option keeps its old key.
DO $$
DECLARE
    skipped integer;
BEGIN
    SELECT count(*) INTO skipped
      FROM option_rekey r JOIN instrument i ON i.id = r.id
     WHERE r.id = r.keep_id
       AND (i.venue, i.symbol) IS DISTINCT FROM ('OPRA', r.occ)
       AND EXISTS (SELECT 1 FROM instrument o WHERE o.venue = 'OPRA' AND o.symbol = r.occ AND o.id <> i.id);
    IF skipped > 0 THEN
        RAISE NOTICE 'options re-key: % option(s) kept their old key; another instrument holds their OPRA symbol', skipped;
    END IF;
END
$$;
UPDATE instrument i SET venue = 'OPRA', symbol = r.occ, updated_at = now()
  FROM option_rekey r
 WHERE i.id = r.id AND r.id = r.keep_id
   AND (i.venue, i.symbol) IS DISTINCT FROM ('OPRA', r.occ)
   AND NOT EXISTS (SELECT 1 FROM instrument o WHERE o.venue = 'OPRA' AND o.symbol = r.occ AND o.id <> i.id);

DROP TABLE option_rekey;
