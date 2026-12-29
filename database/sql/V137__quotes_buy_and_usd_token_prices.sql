-- The native prices of the buy token and of the USD reference token at the
-- time of quoting, like `sell_token_price`. NULL for quotes stored before
-- these columns existed. `usd_token_price` is also NULL for a quote that was
-- computed without that price.
--
-- Rollback: `ALTER TABLE quotes DROP COLUMN buy_token_price, DROP COLUMN usd_token_price;`
ALTER TABLE quotes
    ADD COLUMN buy_token_price double precision,
    ADD COLUMN usd_token_price double precision;
