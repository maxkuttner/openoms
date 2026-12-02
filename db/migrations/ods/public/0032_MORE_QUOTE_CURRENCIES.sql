-- Quote assets Binance lists that the default seed lacked, so their pairs were
-- skipped at instrument-universe load ("unknown currency X"). A migration, not
-- only seed_currencies.sql, so databases created before this get them too.
-- Idempotent: an admin may already have added some under Admin → Currencies.

INSERT INTO currency (code, name, numeric_code, minor_units) VALUES
    ('AED', 'UAE Dirham',          '784', 2),
    ('ARS', 'Argentine Peso',      '032', 2),
    ('COP', 'Colombian Peso',      '170', 2),
    ('IDR', 'Rupiah',              '360', 2),
    ('KZT', 'Tenge',               '398', 2),
    ('MXN', 'Mexican Peso',        '484', 2),
    ('THB', 'Baht',                '764', 2),
    ('ZAR', 'Rand',                '710', 2)
ON CONFLICT (code) DO NOTHING;

-- Crypto quote assets (not ISO 4217): numeric_code NULL, 8 decimals like the others.
INSERT INTO currency (code, name, numeric_code, minor_units) VALUES
    ('EURI',  'Eurite',             NULL, 8),
    ('RLUSD', 'Ripple USD',         NULL, 8),
    ('SOL',   'Solana',             NULL, 8),
    ('U',     'United Stables',     NULL, 8),
    ('USD1',  'World Liberty USD',  NULL, 8),
    ('USDS',  'Sky Dollar',         NULL, 8),
    ('XRP',   'XRP',                NULL, 8)
ON CONFLICT (code) DO NOTHING;
