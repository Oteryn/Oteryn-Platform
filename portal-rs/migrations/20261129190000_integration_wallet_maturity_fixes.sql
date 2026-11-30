-- A held reversal can recover the full purchase through a payer debit and
-- Bazaar allocation while the seller still owes debt.
ALTER TABLE coin_purchase_reversals
    DROP CONSTRAINT coin_purchase_reversals_check,
    DROP CONSTRAINT coin_purchase_reversals_check1,
    DROP CONSTRAINT coin_purchase_reversals_check2,
    DROP CONSTRAINT coin_purchase_reversals_check3,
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

-- Purchase recovery checks for an issued character command before releasing
-- a Wallet service reservation.
CREATE INDEX character_service_orders_reservation ON character_service_orders (reservation_id)
    WHERE reservation_id IS NOT NULL;
