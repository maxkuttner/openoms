-- When an underlying's Options/Futures tab was last opened. The daily contract
-- refresh reloads listings viewed in the last 7 days (or held). checked_at is
-- not enough: the refresh itself renews it, so every listing ever opened would
-- be refreshed forever.
ALTER TABLE derivative_listing ADD COLUMN viewed_at TIMESTAMPTZ;

COMMENT ON COLUMN derivative_listing.viewed_at IS 'When a tab last asked for this listing; the daily refresh covers the last 7 days.';
