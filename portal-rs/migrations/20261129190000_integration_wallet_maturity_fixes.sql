-- Permit a held reversal to retain an actual partial debit. The existing debt
-- view already subtracts both that debit and subsequent credit settlements.
ALTER TABLE coin_purchase_reversals
    DROP CONSTRAINT coin_purchase_reversals_check1,
    DROP CONSTRAINT coin_purchase_reversals_check,
    ADD CONSTRAINT coin_purchase_reversals_debit_outcome_check CHECK (
        (outcome = 'debited' AND debited = coins)
        OR (outcome = 'held' AND debited >= 0 AND debited < coins)
        OR (outcome = 'fenced' AND debited = 0)
    );

-- Purchase recovery checks for an issued character command before releasing
-- a Wallet service reservation.
CREATE INDEX character_service_orders_reservation ON character_service_orders (reservation_id)
    WHERE reservation_id IS NOT NULL;
