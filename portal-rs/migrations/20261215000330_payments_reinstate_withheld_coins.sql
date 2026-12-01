-- Keep the original top-up amount immutable while increasing the same lot
-- by credits posted after a provider reinstates a pre-credit loss.
ALTER TABLE wallet_purchase_lots
    ADD COLUMN reinstated bigint NOT NULL DEFAULT 0 CHECK (reinstated >= 0),
    DROP CONSTRAINT wallet_purchase_lots_check,
    ADD CONSTRAINT wallet_purchase_lots_check
        CHECK (remaining BETWEEN 0 AND credited + reinstated);
