-- Venue trading calendars: the timezone + close time authority.
--
-- These cannot come from the automated venue source. seed_venues.py loads the ISO
-- 10383 MIC registry, and that file carries no timezone column — only country and
-- city (see the note in 0001_CREATE_VENUE_TABLE.sql, which omits timezone for that
-- reason and points here instead). So the mapping is hand-curated, and every venue
-- the OMS can actually book against needs a row.
--
-- What depends on it: an option's `expiry_date` is a bare venue-local DATE (Alpaca
-- sends "YYYY-MM-DD", meaning an ET calendar date). The expiry job derives the real
-- UTC instant as `(expiry_date + close_time) AT TIME ZONE timezone`, so an option
-- whose venue has no calendar row never expires and never stops being subscribed.
-- Preflight names those at boot rather than letting them go quiet.
--
-- Timezone is an IANA name, not an offset: 16:00 in New York is 20:00Z in summer and
-- 21:00Z in winter, and Postgres applies the right one per date.
--
-- open_time is the session open (see 0030_CALENDAR_OPEN_TIME.sql): 09:30 ET for the
-- US equity/option sessions, 17:00 Chicago for CME Globex (which wraps overnight to
-- the 16:00 close), and the European venues IBKR relays at their own local hours
-- (0031_EUROPEAN_CALENDARS.sql). Every row with a close_time has an open_time; NULL on
-- both (crypto) is 24/7, as is any venue without a row.
--
-- close_time is NULL for the crypto venues — they trade 24/7, and spot pairs carry
-- no expiry_date at all, so there is nothing to derive. NULL is the honest value; a
-- placeholder would invent an expiry instant for something that has none.
--
-- The equity/option venues are the MICs alpaca_exchange_to_mic() can emit
-- (src/adapters/alpaca.rs), plus OPRA for the listed options themselves. All US,
-- all 09:30-16:00 ET. close_time also schedules the official-close fetch (~15 min after).
--
-- Run as oms (owner of public), matching seed_currencies.sql. Depends on
-- venue being seeded first — a missing venue silently seeds no calendar, which
-- preflight then reports.

SET ROLE oms;
SET search_path TO public;

INSERT INTO calendar (code, venue_id, timezone, open_time, close_time, description)
SELECT c.code, v.id, c.timezone, c.open_time, c.close_time, c.description
FROM (VALUES
    ('OPRA',    'America/New_York', TIME '09:30', TIME '16:00', 'US listed options (OPRA consolidated)'),
    ('XNAS',    'America/New_York', TIME '09:30', TIME '16:00', 'Nasdaq'),
    ('XNYS',    'America/New_York', TIME '09:30', TIME '16:00', 'New York Stock Exchange'),
    ('ARCX',    'America/New_York', TIME '09:30', TIME '16:00', 'NYSE Arca'),
    ('XASE',    'America/New_York', TIME '09:30', TIME '16:00', 'NYSE American'),
    ('BATS',    'America/New_York', TIME '09:30', TIME '16:00', 'Cboe BZX'),
    ('IEXG',    'America/New_York', TIME '09:30', TIME '16:00', 'IEX'),
    ('OTCM',    'America/New_York', TIME '09:30', TIME '16:00', 'OTC Markets'),
    ('XCME',    'America/Chicago',  TIME '17:00', TIME '16:00', 'CME Globex index futures'),
    ('XETR',    'Europe/Berlin',    TIME '09:00', TIME '17:30', 'Xetra'),
    ('XEUR',    'Europe/Berlin',    TIME '08:00', TIME '22:00', 'Eurex'),
    ('XSWX',    'Europe/Zurich',    TIME '09:00', TIME '17:30', 'SIX Swiss Exchange'),
    ('XLON',    'Europe/London',    TIME '08:00', TIME '16:30', 'London Stock Exchange'),
    ('BINANCE', 'UTC',              NULL,         NULL,         'Binance — 24/7, no close'),
    ('BYBIT',   'UTC',              NULL,         NULL,         'Bybit — 24/7, no close')
) AS c(code, timezone, open_time, close_time, description)
JOIN venue v ON v.code = c.code
ON CONFLICT (code) DO UPDATE SET
    venue_id    = EXCLUDED.venue_id,
    timezone    = EXCLUDED.timezone,
    open_time   = EXCLUDED.open_time,
    close_time  = EXCLUDED.close_time,
    description = EXCLUDED.description,
    updated_at  = now();

RESET ROLE;
