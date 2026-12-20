-- The column addition locks accounts through reconciliation and mirroring.
-- Retain the displaced canonical value when both inputs are populated, since
-- owner audits cannot identify the writer.
ALTER TABLE accounts ADD COLUMN display_name_before_mirroring text;

CREATE FUNCTION retain_rollback_display_name_candidate() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.status = 'closed' THEN
        NEW.display_name_before_mirroring := NULL;
    ELSIF OLD.display_name = OLD.profile_display_name
          AND NEW.display_name IS DISTINCT FROM OLD.display_name THEN
        -- A subsequent effective save resolves the conflict.
        NEW.display_name_before_mirroring := NULL;
    ELSIF OLD.display_name <> '' AND OLD.profile_display_name <> ''
          AND OLD.display_name IS DISTINCT FROM OLD.profile_display_name
          AND NEW.display_name = OLD.profile_display_name THEN
        NEW.display_name_before_mirroring := OLD.display_name;
    END IF;
    RETURN NEW;
END;
$$;

-- PostgreSQL orders triggers by name. After installation this runs after the
-- mirror so a save through either column retires the candidate.
CREATE TRIGGER account_display_names_sync_retain_candidate
    BEFORE UPDATE OF display_name, profile_display_name, status ON accounts
    FOR EACH ROW EXECUTE FUNCTION retain_rollback_display_name_candidate();

-- Reconcile rollback writes before installing the mirror in the same transaction.
DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM _sqlx_migrations WHERE version = 20261207100160 AND success) THEN
        -- The mirror was installed by an earlier release. Its backfill already
        -- consumed any divergence, so there is nothing left to reconcile.
        RETURN;
    END IF;

    WITH divergent AS (
        SELECT id, display_name, profile_display_name
        FROM accounts
        WHERE status <> 'closed' AND display_name IS DISTINCT FROM profile_display_name
    ), latest_edit AS (
        SELECT DISTINCT ON (a.id) a.id, e.action,
            e.before->>'has_display_name' = 'true'
                AND e.after->>'has_display_name' = 'false' AS cleared
        FROM divergent a
        JOIN audit_log e ON e.target = a.id::text
        WHERE ((e.action = 'account.profile.updated' AND e.actor = a.id)
               OR (e.action = 'players.account.edited' AND e.after->>'field' = 'display-name'))
          AND uuid_extract_timestamp(e.id) >= (
              SELECT installed_on FROM _sqlx_migrations WHERE version = 20261202102900 AND success
          )
        -- Audit UUIDs are generated after locking the account. created_at is
        -- the transaction start time, which can predate a preceding writer.
        ORDER BY a.id, e.id DESC
    ), resolved AS (
        SELECT a.id, CASE
            WHEN e.action = 'players.account.edited' THEN a.display_name
            WHEN e.cleared THEN ''
            -- Canonicalization emptied the legacy column. A populated legacy
            -- value came from a rollback writer after that cutover.
            ELSE coalesce(nullif(a.profile_display_name, ''), a.display_name)
        END AS name
        FROM divergent a LEFT JOIN latest_edit e ON e.id = a.id
    )
    UPDATE accounts a SET display_name = r.name
    FROM resolved r
    WHERE a.id = r.id AND a.display_name IS DISTINCT FROM r.name;
END;
$$;
