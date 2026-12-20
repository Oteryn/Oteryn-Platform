CREATE TABLE atlas_removed_marker_receipts (
    account_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    operation_id uuid NOT NULL,
    marker_id uuid NOT NULL,
    request_digest bytea NOT NULL CHECK (octet_length(request_digest) = 32),
    PRIMARY KEY (account_id, operation_id)
);

CREATE FUNCTION atlas_marker_request_digest(uuid, integer, integer, smallint, text)
RETURNS bytea LANGUAGE sql IMMUTABLE STRICT AS $$
    SELECT sha256(convert_to(jsonb_build_array($1, $2, $3, $4, $5)::text, 'UTF8'))
$$;

CREATE FUNCTION platform_dispose_atlas_marker_receipts() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM atlas_removed_marker_receipts WHERE account_id = NEW.account_id;
    RETURN NEW;
END;
$$;

CREATE TRIGGER atlas_marker_receipts_account_disposal
    AFTER UPDATE OF disposed_at ON account_terminations
    FOR EACH ROW WHEN (OLD.disposed_at IS NULL AND NEW.disposed_at IS NOT NULL)
    EXECUTE FUNCTION platform_dispose_atlas_marker_receipts();
