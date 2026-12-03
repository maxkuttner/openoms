-- Two changes to derivative_listing for the Options/Futures tabs.
--
-- 1. A futures listing belongs to its ROOT, not to the contract that was picked:
--    ESH7 and ESM7 share one ES listing (one load, one refresh), and the expiry
--    sweep deleting a contract must not take the listing with it. Futures rows
--    set future_root and leave underlying_id NULL; every other row is keyed by
--    its underlying instrument as before. Exactly one of the two is set.
--
-- 2. viewed_at: when a tab last asked for the listing. The daily refresh reloads
--    listings viewed in the last 7 days (or held). checked_at is not enough: the
--    refresh itself renews it, so every listing ever opened would be refreshed
--    forever.
ALTER TABLE derivative_listing DROP CONSTRAINT derivative_listing_pkey;
ALTER TABLE derivative_listing ALTER COLUMN underlying_id DROP NOT NULL;
ALTER TABLE derivative_listing ADD COLUMN future_root TEXT;
ALTER TABLE derivative_listing ADD COLUMN viewed_at TIMESTAMPTZ;
ALTER TABLE derivative_listing ADD CONSTRAINT derivative_listing_one_subject
    CHECK ((underlying_id IS NULL) <> (future_root IS NULL));

CREATE UNIQUE INDEX uq_derivative_listing_underlying
    ON derivative_listing (underlying_id, venue, kind) WHERE underlying_id IS NOT NULL;
CREATE UNIQUE INDEX uq_derivative_listing_root
    ON derivative_listing (future_root, venue, kind) WHERE future_root IS NOT NULL;

COMMENT ON COLUMN derivative_listing.future_root IS 'Futures listings: the root (future_root.code); underlying_id is NULL then.';
COMMENT ON COLUMN derivative_listing.viewed_at IS 'When a tab last asked for this listing; the daily refresh covers the last 7 days.';
