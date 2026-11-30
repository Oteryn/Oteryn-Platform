-- Upgrades from integration-14 already have the contract's generated column
-- and index. Stage their names while the staff recovery migration runs.
DO $$
BEGIN
    IF to_regclass('support_enforcement_replacement_results') IS NOT NULL THEN
        ALTER TABLE support_enforcement_results RENAME COLUMN recovery_generation TO contract_recovery_generation;
        ALTER INDEX support_enforcement_results_generation RENAME TO support_enforcement_contract_results_generation;
    END IF;
END;
$$;
