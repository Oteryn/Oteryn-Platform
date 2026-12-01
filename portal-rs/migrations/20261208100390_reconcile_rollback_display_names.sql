-- The portal migrator runs this and the mirror installation in one transaction.
DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM _sqlx_migrations WHERE version = 20261207100160 AND success) THEN
        -- The mirror was installed by an earlier release. Its backfill already
        -- consumed any divergence, so there is nothing left to reconcile.
        RETURN;
    END IF;

    -- The mirror migration takes this lock for its constraint change.
    -- Acquire it before reading so a legacy save cannot slip between the steps.
    LOCK TABLE accounts IN ACCESS EXCLUSIVE MODE;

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
