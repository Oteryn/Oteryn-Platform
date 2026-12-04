-- The onboarding editions were installed after the first history backfill.
-- SQLx records installed_on in the same transaction that seeded these pages.
DROP TRIGGER editorial_revisions_defer_onboarding_seed ON editorial_revisions;
DROP FUNCTION defer_onboarding_seed_baseline();

WITH seeded_editions AS (
    SELECT p.id, p.slug, language.locale, p.created_at AS seeded_at
    FROM pages p
    JOIN _sqlx_migrations m ON m.version = 20261124120002 AND m.success
                           AND m.installed_on = p.created_at
    CROSS JOIN (VALUES ('en'), ('pl')) AS language(locale)
    WHERE p.slug IN ('getting-started', 'rules', 'server-information', 'support',
                     'report-a-bug', 'faq-account-access', 'faq-client-download', 'faq-ticket-replies')
), candidates AS (
    SELECT s.*, CASE WHEN first_edit.id IS NULL THEN to_jsonb(e)
                     ELSE first_edit.snapshot END AS snapshot
    FROM seeded_editions s
    LEFT JOIN LATERAL (
        -- Only the first mutation can establish the seed. A schedule contains
        -- both editions, while a delete may identify its locale only in before.
        SELECT a.id, CASE WHEN a.action = 'cms.page.scheduled' THEN a.before -> s.locale
                          ELSE a.before END AS snapshot
        FROM audit_log a
        WHERE a.target = s.slug AND a.created_at >= s.seeded_at
          AND (a.action = 'cms.page.scheduled'
               OR (a.action IN ('cms.page.saved', 'cms.page.deleted', 'cms.page.restored')
                   AND COALESCE(a.before->>'locale', a.after->>'locale') = s.locale))
        ORDER BY a.id
        LIMIT 1
    ) first_edit ON true
    LEFT JOIN editorial_pages e ON e.page_id = s.id AND e.locale = s.locale
                               AND first_edit.id IS NULL
)
INSERT INTO editorial_revisions (kind, object_key, locale, saved_at, baseline, snapshot)
SELECT 'page', slug, locale, seeded_at, true, snapshot
FROM candidates c
WHERE snapshot ->> 'page_id' = id::text
      AND snapshot ->> 'locale' = locale
      AND jsonb_typeof(snapshot -> 'title') = 'string'
      AND jsonb_typeof(snapshot -> 'body') = 'string'
      AND snapshot ->> 'expires_at' IS NULL
      AND snapshot ->> 'legal_version' IS NULL
      AND snapshot ->> 'legal_effective_date' IS NULL
      -- A rescheduled, edited or recreated row cannot have all three seed
      -- timestamps. Compare instants and reject invalid legacy audit values.
      AND NOT EXISTS (
          SELECT FROM (VALUES (snapshot ->> 'created_at'), (snapshot ->> 'updated_at'),
                              (snapshot ->> 'published_at')) AS timestamps(value)
          WHERE CASE WHEN pg_input_is_valid(value, 'timestamptz') THEN value::timestamptz END
                IS DISTINCT FROM seeded_at
      )
    AND NOT EXISTS (
        SELECT FROM editorial_revisions r
        WHERE r.kind = 'page' AND r.object_key = c.slug AND r.locale = c.locale
          AND r.baseline AND r.saved_at = c.seeded_at AND r.snapshot ->> 'page_id' = c.id::text
    );
