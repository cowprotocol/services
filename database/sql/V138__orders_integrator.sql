-- The integrator that placed the order: the value of the `X-Integrator`
-- header of the order creation request. NULL for an order placed without the
-- header, which includes every onchain order and every existing order.
--
-- Rollback: `ALTER TABLE orders DROP COLUMN integrator;`
ALTER TABLE orders ADD COLUMN IF NOT EXISTS integrator text;
