-- Run under the account table lock before either destructive backfill.
CREATE TEMP TABLE display_name_cutover ON COMMIT DROP AS
WITH cut AS (
    SELECT (SELECT installed_on FROM _sqlx_migrations
            WHERE version = 20261202102900 AND success) AS canonicalized_at
), disputed AS MATERIALIZED (
    SELECT id, display_name, profile_display_name
    FROM accounts
    WHERE status <> 'closed' AND display_name IS DISTINCT FROM profile_display_name
), edits AS (
    -- PostgreSQL uuidv7() encodes sub-millisecond time in rand_a.
    -- Ignore the random suffix, which cannot break a tie across sessions.
    SELECT a.id, e.action, e.after, left(e.id::text, 18) COLLATE "C" AS written_at
    FROM disputed a
    JOIN audit_log e ON e.target = a.id::text
    CROSS JOIN cut
    WHERE ((e.action = 'account.profile.updated' AND e.actor = a.id)
           OR (e.action = 'players.account.edited' AND e.after->>'field' = 'display-name'))
      AND uuid_extract_version(e.id) = 7
      AND (cut.canonicalized_at IS NULL
           OR uuid_extract_timestamp(e.id) >= date_trunc('milliseconds', cut.canonicalized_at))
), ordered AS (
    SELECT id, max(written_at) FILTER (WHERE action = 'players.account.edited') AS staff_at,
           max(written_at) FILTER (WHERE action = 'account.profile.updated') AS owner_at,
           max(written_at) FILTER (WHERE action = 'account.profile.updated'
                                    AND after->>'has_display_name' = 'false') AS owner_clear_at,
           max(written_at) FILTER (WHERE action = 'account.profile.updated'
                                    AND after->>'has_display_name' = 'true') AS owner_set_at
    FROM edits
    GROUP BY id
), resolved AS (
    SELECT a.*,
           CASE
               WHEN e.staff_at IS NOT NULL AND (e.owner_at IS NULL OR e.staff_at >= e.owner_at)
                   THEN false
               -- A clear can identify the writer when exactly one column
               -- is empty. Otherwise retain the legacy preference provisionally.
               WHEN e.owner_clear_at = e.owner_at
                    AND e.owner_set_at IS DISTINCT FROM e.owner_at
                    AND (a.profile_display_name = '' OR a.display_name = '')
                   THEN a.profile_display_name = ''
               WHEN a.profile_display_name <> '' THEN true
               ELSE false
           END AS use_legacy,
           CASE
               -- Audit IDs are generated under the account lock. Timestamp
               -- ties have no reliable order across database backends.
               WHEN cut.canonicalized_at IS NULL THEN
                   e.staff_at = e.owner_at
                   OR (e.staff_at IS NULL AND a.display_name <> '')
                   OR (e.owner_at IS NULL AND a.profile_display_name <> '')
               -- Both owner binaries emit identical audit events. Preserve
               -- the other side of a possible write, including explicit clears.
               ELSE e.staff_at = e.owner_at
                    OR ((e.staff_at IS NULL OR e.owner_at > e.staff_at)
                        AND (e.owner_at IS NULL OR (a.display_name <> '' AND a.profile_display_name <> '')
                             OR e.owner_clear_at = e.owner_set_at))
           END AS retain_alternate
    FROM disputed a
    LEFT JOIN ordered e USING (id)
    CROSS JOIN cut
    WHERE a.profile_display_name <> '' OR e.owner_clear_at IS NOT NULL
)
SELECT id,
       CASE WHEN use_legacy THEN profile_display_name ELSE display_name END AS live_name,
       CASE WHEN retain_alternate
            THEN CASE WHEN use_legacy THEN display_name ELSE profile_display_name END
       END AS candidate
FROM resolved
