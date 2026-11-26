-- The local time a venue's trading session opens, beside `close_time`. Together
-- they say whether a venue is open now. When open_time > close_time the session
-- wraps overnight: CME Globex opens 17:00 Chicago and closes 16:00 the next day.
--
-- Nullable on purpose. A venue with no calendar row, or no open_time, is treated as
-- open 24/7 (crypto) rather than given an invented hour.
--
-- Migrations run before the seed scripts on a fresh install, so the UPDATE below only
-- reaches calendars that already exist (XCME from 0028, or an upgraded install).
-- seed_calendars.sql carries the same values for the rest.

ALTER TABLE calendar ADD COLUMN open_time TIME;

UPDATE calendar SET open_time = TIME '09:30' WHERE code IN ('XNYS', 'XNAS', 'OPRA', 'ARCX', 'XASE', 'BATS', 'IEXG', 'OTCM');
UPDATE calendar SET open_time = TIME '17:00' WHERE code = 'XCME';
