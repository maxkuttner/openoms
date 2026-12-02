-- Seed common ISO 4217 currencies (idempotent). Instruments FK to currency(code),
-- so at minimum USD must exist before the instrument seeder runs.
-- Run as oms (owner of public). New currencies go in a public migration (see
-- 0032_MORE_QUOTE_CURRENCIES.sql) so existing databases get them; an admin can
-- also add one under Admin → Trading → Currencies.

SET ROLE oms;
SET search_path TO public;

INSERT INTO currency (code, name, numeric_code, minor_units) VALUES
    ('USD', 'US Dollar',            '840', 2),
    ('EUR', 'Euro',                 '978', 2),
    ('GBP', 'Pound Sterling',       '826', 2),
    ('JPY', 'Yen',                  '392', 0),
    ('CHF', 'Swiss Franc',          '756', 2),
    ('CAD', 'Canadian Dollar',      '124', 2),
    ('AUD', 'Australian Dollar',    '036', 2),
    ('NZD', 'New Zealand Dollar',   '554', 2),
    ('HKD', 'Hong Kong Dollar',     '344', 2),
    ('CNY', 'Yuan Renminbi',        '156', 2),
    ('SGD', 'Singapore Dollar',     '702', 2),
    ('SEK', 'Swedish Krona',        '752', 2),
    ('NOK', 'Norwegian Krone',      '578', 2),
    ('DKK', 'Danish Krone',         '208', 2)
ON CONFLICT (code) DO NOTHING;

-- Crypto quote assets (not ISO 4217). Binance/Bybit pairs quote in these, so they
-- must exist for a crypto pair's currency FK. numeric_code is NULL (no ISO code).
INSERT INTO currency (code, name, numeric_code, minor_units) VALUES
    ('USDT', 'Tether USD',          NULL,  8),
    ('USDC', 'USD Coin',            NULL,  8),
    ('BUSD', 'Binance USD',         NULL,  8),
    ('FDUSD','First Digital USD',   NULL,  8),
    ('TUSD', 'TrueUSD',             NULL,  8),
    ('DAI',  'Dai',                 NULL,  8),
    ('BTC',  'Bitcoin',             NULL,  8),
    ('ETH',  'Ether',               NULL,  8),
    ('BNB',  'BNB',                 NULL,  8),
    ('TRY',  'Turkish Lira',        '949', 2),
    ('BRL',  'Brazilian Real',      '986', 2)
ON CONFLICT (code) DO NOTHING;

RESET ROLE;
