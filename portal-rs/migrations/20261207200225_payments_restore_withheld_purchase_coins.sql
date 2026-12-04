ALTER TABLE wallet_purchase_lots
    ADD COLUMN restored_withheld bigint NOT NULL DEFAULT 0 CHECK (restored_withheld >= 0);

DO $$
DECLARE
    old_check text;
BEGIN
    SELECT conname INTO STRICT old_check
    FROM pg_constraint
    WHERE conrelid = 'wallet_purchase_lots'::regclass
      AND contype = 'c'
      AND pg_get_constraintdef(oid) LIKE '%remaining >= 0%'
      AND pg_get_constraintdef(oid) LIKE '%remaining <= credited%';
    EXECUTE format('ALTER TABLE wallet_purchase_lots DROP CONSTRAINT %I', old_check);
END
$$;

ALTER TABLE wallet_purchase_lots
    ADD CONSTRAINT wallet_purchase_lots_remaining_with_restoration_check
        CHECK (remaining BETWEEN 0 AND credited + restored_withheld);
