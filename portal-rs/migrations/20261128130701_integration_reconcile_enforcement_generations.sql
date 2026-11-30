-- Both migrations derive the same generation from immutable receipt bytes.
-- Keep the contract's definition, which also supports replacement epochs.
ALTER TABLE support_enforcement_results DROP COLUMN recovery_generation;
DO $$
BEGIN
    IF to_regclass('support_enforcement_replacement_results') IS NOT NULL THEN
        ALTER TABLE support_enforcement_results RENAME COLUMN contract_recovery_generation TO recovery_generation;
        ALTER INDEX support_enforcement_contract_results_generation RENAME TO support_enforcement_results_generation;
    END IF;
END;
$$;
