-- Lets the autopilot write the per-order penalty caps (CIP-87). Auctions from
-- before this migration keep the zero generated for each order: no cap was
-- computed for them. NULL is for auctions created while penalty caps are not
-- configured.
ALTER TABLE solana.competition_auctions
    ALTER COLUMN penalty_caps_native DROP EXPRESSION;
