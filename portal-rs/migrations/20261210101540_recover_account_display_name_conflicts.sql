-- The portal migrator snapshots disputed rows under the account table lock
-- before applying the immutable canonicalization and mirror migrations.
DO $$
BEGIN
    IF to_regclass('pg_temp.display_name_cutover') IS NOT NULL THEN
        UPDATE accounts a SET display_name = c.live_name, profile_display_name = c.live_name
        FROM pg_temp.display_name_cutover c
        WHERE a.id = c.id AND a.display_name IS DISTINCT FROM c.live_name;

        UPDATE accounts a SET display_name_before_mirroring = c.candidate
        FROM pg_temp.display_name_cutover c
        WHERE a.id = c.id AND a.display_name_before_mirroring IS DISTINCT FROM c.candidate;
    END IF;
END;
$$;

-- For a cutover that already ran without the snapshot, import the two values
-- from an isolated pre-cutover restore. Only the database operator can call
-- this and the currently live value is never replaced by the import.
CREATE FUNCTION recover_account_display_name_conflict(
    account uuid, cut_version bigint, canonical_before text, legacy_before text
) RETURNS boolean LANGUAGE plpgsql AS $$
DECLARE
    cut_at timestamptz;
    live_name text;
BEGIN
    IF cut_version IS NULL OR cut_version NOT IN (20261202102900, 20261207100160)
        OR canonical_before IS NULL OR legacy_before IS NULL
        OR canonical_before = legacy_before
        OR length(canonical_before) > 80 OR length(legacy_before) > 80 THEN
        RETURN false;
    END IF;

    SELECT date_trunc('milliseconds', cut.installed_on) INTO cut_at
    FROM _sqlx_migrations cut
    JOIN _sqlx_migrations repair ON repair.version = 20261210101540 AND repair.success
    WHERE cut.version = cut_version AND cut.success
      AND cut.installed_on < repair.installed_on;
    IF NOT FOUND THEN
        RETURN false;
    END IF;

    SELECT a.display_name INTO live_name
    FROM accounts a
    WHERE a.id = account AND a.status <> 'closed'
      AND a.display_name = a.profile_display_name
      AND a.display_name_before_mirroring IS NULL
    FOR UPDATE;
    IF NOT FOUND OR live_name NOT IN (canonical_before, legacy_before) THEN
        RETURN false;
    END IF;

    IF EXISTS (
        SELECT FROM audit_log e WHERE e.target = account::text
        AND (e.action = 'account.display_name.recovered'
             OR (uuid_extract_timestamp(e.id) >= cut_at
                 AND ((e.action = 'account.profile.updated' AND e.actor = account)
                      OR (e.action = 'players.account.edited' AND e.after->>'field' = 'display-name'))))
    ) THEN
        RETURN false;
    END IF;

    UPDATE accounts SET display_name_before_mirroring =
        CASE WHEN live_name = canonical_before THEN legacy_before ELSE canonical_before END
    WHERE id = account;
    INSERT INTO audit_log(action,target,before,after,request_id)
    VALUES ('account.display_name.recovered',account::text,'{}',
            jsonb_build_object('cut_version',cut_version),uuidv7());
    RETURN true;
END;
$$;

REVOKE ALL ON FUNCTION recover_account_display_name_conflict(uuid, bigint, text, text) FROM PUBLIC;
