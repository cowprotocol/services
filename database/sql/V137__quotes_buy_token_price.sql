-- The native price of the buy token at the time of quoting, like
-- `sell_token_price`. NULL for quotes stored before this column existed.
--
-- Rollback: `ALTER TABLE quotes DROP COLUMN buy_token_price;`
ALTER TABLE quotes ADD COLUMN buy_token_price double precision;
