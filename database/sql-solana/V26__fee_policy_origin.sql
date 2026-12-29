-- Whether a fee policy was configured by the protocol or requested by a
-- partner via the order's app data. A policy stored without an origin is the
-- protocol's.
CREATE TYPE solana.PolicyOrigin AS ENUM ('protocol', 'partner');

ALTER TABLE solana.fee_policies
    ADD COLUMN origin solana.PolicyOrigin NOT NULL DEFAULT 'protocol';
