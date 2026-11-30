-- Trading calendars for the European venues IBKR relays, so they are not read
-- as open 24/7 (a venue without a calendar row is): their quotes stop counting
-- after the close and their closes are fetched per local session, not per UTC day.
--
--   XETR  Xetra              09:00–17:30 Europe/Berlin
--   XEUR  Eurex              08:00–22:00 Europe/Berlin
--   XSWX  SIX Swiss Exchange 09:00–17:30 Europe/Zurich
--   XLON  London Stock Exch. 08:00–16:30 Europe/London
--
-- Holidays are not seeded (none are for any venue yet). Migrations run before the
-- seed scripts on a fresh install, so this only reaches venues that already exist
-- (an upgraded install); seed_calendars.sql carries the same rows for the rest.

INSERT INTO calendar (code, venue_id, timezone, open_time, close_time, description)
SELECT c.code, v.id, c.timezone, c.open_time, c.close_time, c.description
FROM (VALUES
    ('XETR', 'Europe/Berlin', TIME '09:00', TIME '17:30', 'Xetra'),
    ('XEUR', 'Europe/Berlin', TIME '08:00', TIME '22:00', 'Eurex'),
    ('XSWX', 'Europe/Zurich', TIME '09:00', TIME '17:30', 'SIX Swiss Exchange'),
    ('XLON', 'Europe/London', TIME '08:00', TIME '16:30', 'London Stock Exchange')
) AS c(code, timezone, open_time, close_time, description)
JOIN venue v ON v.code = c.code
ON CONFLICT (code) DO UPDATE SET
    venue_id    = EXCLUDED.venue_id,
    timezone    = EXCLUDED.timezone,
    open_time   = EXCLUDED.open_time,
    close_time  = EXCLUDED.close_time,
    description = EXCLUDED.description,
    updated_at  = now();
