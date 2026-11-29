-- Replace the recovery checks on either side of the Wallet maturity migration.
-- A held reversal can account for the full payer amount while the seller owes debt.
ALTER TABLE coin_purchase_reversals
    DROP CONSTRAINT IF EXISTS coin_purchase_reversals_check,
    DROP CONSTRAINT IF EXISTS coin_purchase_reversals_check1,
    DROP CONSTRAINT coin_purchase_reversals_check2,
    DROP CONSTRAINT coin_purchase_reversals_check3,
    DROP CONSTRAINT IF EXISTS coin_purchase_reversals_debit_outcome_check,
    DROP CONSTRAINT coin_purchase_reversals_outcome_check,
    ADD CONSTRAINT coin_purchase_reversals_recovery_check CHECK (
        bazaar_allocated BETWEEN 0 AND coins
        AND debited BETWEEN 0 AND coins - bazaar_allocated
        AND (
            (outcome = 'debited' AND debited = coins - bazaar_allocated)
            OR (outcome = 'held' AND debited < coins)
            OR (outcome = 'fenced' AND debited = 0 AND bazaar_allocated = 0)
        )
    );
