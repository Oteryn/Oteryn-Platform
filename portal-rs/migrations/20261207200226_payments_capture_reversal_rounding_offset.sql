ALTER TABLE bazaar_capture_reversal_allocations
    ADD COLUMN gross_before bigint CHECK (gross_before >= 0);
