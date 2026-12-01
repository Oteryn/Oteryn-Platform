-- Keep a receipt independently of marker deletion and report moderation.
CREATE TABLE atlas_submission_receipts (
    account_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    request_id uuid NOT NULL,
    fingerprint bytea NOT NULL CHECK (octet_length(fingerprint) = 32),
    result_id uuid NOT NULL,
    PRIMARY KEY (account_id, request_id)
);

CREATE FUNCTION atlas_dispose_submission_receipts() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM atlas_submission_receipts WHERE account_id = NEW.account_id;
    RETURN NEW;
END;
$$;

CREATE TRIGGER atlas_dispose_submission_receipts
AFTER UPDATE OF disposed_at ON account_terminations
FOR EACH ROW WHEN (OLD.disposed_at IS NULL AND NEW.disposed_at IS NOT NULL)
EXECUTE FUNCTION atlas_dispose_submission_receipts();
