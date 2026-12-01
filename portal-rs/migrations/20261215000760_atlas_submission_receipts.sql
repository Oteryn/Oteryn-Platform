-- A receipt survives removal of a marker and carries no annotation text.
CREATE TABLE atlas_submission_receipts (
    account_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    kind text NOT NULL CHECK (kind IN ('marker', 'report')),
    operation_id uuid NOT NULL,
    request_digest bytea NOT NULL CHECK (octet_length(request_digest) = 32),
    result_id uuid NOT NULL,
    PRIMARY KEY (account_id, kind, operation_id)
);

-- Account disposal is transactional, and may retain the anonymized account row.
CREATE FUNCTION platform_dispose_atlas_receipts() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM atlas_submission_receipts WHERE account_id = NEW.account_id;
    RETURN NEW;
END;
$$;

CREATE TRIGGER atlas_receipts_account_disposal
    AFTER UPDATE OF disposed_at ON account_terminations
    FOR EACH ROW WHEN (OLD.disposed_at IS NULL AND NEW.disposed_at IS NOT NULL)
    EXECUTE FUNCTION platform_dispose_atlas_receipts();
