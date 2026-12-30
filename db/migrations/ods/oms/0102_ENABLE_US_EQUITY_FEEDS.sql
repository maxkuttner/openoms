-- Alpaca (SIP) and Databento EQUS.MINI now price US stocks. Their rows on the US
-- stock venues were seeded off while neither had a feed. Turn them on; the order
-- stays as it is, so a user's ranking is kept.

UPDATE venue_source
   SET enabled = true
 WHERE product IN ('ALPACA', 'DATABENTO_EQUS_MINI')
   AND venue IN ('XNAS', 'XNYS', 'ARCX', 'XASE', 'BATS', 'IEXG', 'OTCM');
