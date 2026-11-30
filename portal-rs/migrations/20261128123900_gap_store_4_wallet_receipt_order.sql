-- T29 left no marker for the initial identity backfill. Record the boundary
-- only when the schema owner supplies verified pre-T29 entry IDs.
CREATE TABLE wallet_receipt_cutover (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    last_legacy_sequence bigint NOT NULL CHECK (last_legacy_sequence > 0),
    evidence_ref text NOT NULL CHECK (btrim(evidence_ref) <> '')
);

CREATE FUNCTION wallet_verify_receipt_cutover() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    entry_count bigint;
    distinct_count bigint;
BEGIN
    -- Runtime roles may inherit default DML privileges on new tables.
    IF current_user <> (SELECT pg_get_userbyid(relowner) FROM pg_class WHERE oid = TG_RELID) THEN
        RAISE EXCEPTION 'only the wallet receipt cutover table owner may record evidence'
            USING ERRCODE = '42501';
    END IF;

    SELECT count(*), count(DISTINCT id) INTO entry_count, distinct_count
    FROM pg_temp.wallet_pre_sequence_entries;

    -- T29 assigned the original entries exactly the sequence values 1..N.
    -- Unique IDs and sequences make this an exact set comparison.
    IF entry_count = 0 OR entry_count <> distinct_count OR EXISTS (
        SELECT 1
        FROM pg_temp.wallet_pre_sequence_entries evidence
        LEFT JOIN wallet_entries entry ON entry.id = evidence.id
        WHERE entry.entry_sequence IS NULL OR entry.entry_sequence NOT BETWEEN 1 AND entry_count
    ) THEN
        RAISE EXCEPTION 'wallet receipt evidence does not match the initial sequence prefix'
            USING ERRCODE = '23514';
    END IF;

    NEW.last_legacy_sequence := entry_count;
    RETURN NEW;
END;
$$;

CREATE TRIGGER wallet_receipt_cutover_verify BEFORE INSERT
    ON wallet_receipt_cutover FOR EACH ROW EXECUTE FUNCTION wallet_verify_receipt_cutover();
CREATE TRIGGER wallet_receipt_cutover_immutable BEFORE UPDATE OR DELETE OR TRUNCATE
    ON wallet_receipt_cutover FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();
