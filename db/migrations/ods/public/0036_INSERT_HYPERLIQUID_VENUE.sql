-- Hyperliquid perpetuals are seeded with venue 'HYPERLIQUID' (broker-first, like the
-- other crypto venues), so the venue must exist before the first universe load or every
-- perpetual fails the instrument.venue FK. Fresh installs get it from
-- db/scripts/seed_crypto_venues.sql too; this covers databases seeded earlier.
INSERT INTO venue (code, name, mic, status) VALUES ('HYPERLIQUID', 'Hyperliquid', NULL, 'ACTIVE')
ON CONFLICT (code) DO NOTHING;
