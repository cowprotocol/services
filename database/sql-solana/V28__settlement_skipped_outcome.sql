-- `skipped`: the autopilot skipped the winner before dispatch, so no driver
-- was asked to settle it.
ALTER TABLE solana.settlement_executions
    DROP CONSTRAINT settlement_executions_outcome_check,
    ADD CONSTRAINT settlement_executions_outcome_check
        CHECK (outcome IN ('landed', 'rejected', 'reverted', 'skipped', 'timeout'));
