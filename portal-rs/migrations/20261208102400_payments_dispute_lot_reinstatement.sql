-- Keep the original top-up quantity immutable. A dispute win may add the
-- previously withheld portion to the same lot, with its original maturity.
ALTER TABLE wallet_purchase_lots
    ADD COLUMN reinstated bigint NOT NULL DEFAULT 0 CHECK (reinstated >= 0),
    DROP CONSTRAINT wallet_purchase_lots_check,
    ADD CONSTRAINT wallet_purchase_lots_check
        CHECK (remaining BETWEEN 0 AND credited + reinstated);
