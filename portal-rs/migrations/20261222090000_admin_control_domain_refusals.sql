-- A signed Game refusal may carry a domain code of the pinned result contract,
-- not only a transport code. Every code allowed before stays allowed. The
-- application accepts the exact list.
DO $$
DECLARE
    existing text;
BEGIN
    SELECT conname INTO STRICT existing FROM pg_constraint
        WHERE conrelid = 'admin_control_results'::regclass AND contype = 'c'
          AND pg_get_constraintdef(oid) LIKE '%^ADM_[A-Z%';
    EXECUTE format('ALTER TABLE admin_control_results DROP CONSTRAINT %I', existing);
END;
$$;
ALTER TABLE admin_control_results ADD CONSTRAINT admin_control_results_error_code_check
    CHECK (error_code IS NULL
        OR error_code ~ '^ADM_[A-Z0-9_]{1,100}$'
        OR (error_code ~ '^[A-Z][A-Z0-9]*(_[A-Z0-9]+)+$' AND length(error_code) <= 104));
