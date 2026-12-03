ALTER TABLE wallet_purchase_lots
    ADD COLUMN restored_withheld bigint NOT NULL DEFAULT 0 CHECK (restored_withheld >= 0),
    DROP CONSTRAINT wallet_purchase_lots_remaining_check,
    ADD CONSTRAINT wallet_purchase_lots_remaining_with_restoration_check
        CHECK (remaining BETWEEN 0 AND credited + restored_withheld);
