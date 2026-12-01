-- The onboarding editions were installed after the first history backfill.
-- SQLx records installed_on in the same transaction that seeded these pages.
WITH seeded_editions AS (
    SELECT p.id, p.slug, language.locale, p.created_at AS seeded_at
    FROM pages p
    JOIN _sqlx_migrations m ON m.version = 20261124120002 AND m.success
                           AND m.installed_on = p.created_at
    CROSS JOIN (VALUES ('en'), ('pl')) AS language(locale)
    WHERE p.slug IN ('getting-started', 'rules', 'server-information', 'support',
                     'report-a-bug', 'faq-account-access', 'faq-client-download', 'faq-ticket-replies')
), images AS (
    -- A schedule has both editions. Older save/delete events store one row in
    -- before, and a delete has no locale in its null after-image.
    SELECT s.*, a.id AS audit_id, false AS recorded,
           CASE WHEN a.action = 'cms.page.scheduled' THEN a.before -> s.locale
                ELSE a.before END AS snapshot
    FROM seeded_editions s
    JOIN audit_log a ON a.target = s.slug
    WHERE a.action IN ('cms.page.scheduled', 'cms.page.saved', 'cms.page.deleted', 'cms.page.restored')
    UNION ALL
    SELECT s.*, NULL, false, to_jsonb(e)
    FROM seeded_editions s
    JOIN editorial_pages e ON e.page_id = s.id AND e.locale = s.locale
    UNION ALL
    SELECT s.*, NULL, true, r.snapshot
    FROM seeded_editions s
    JOIN editorial_revisions r ON r.kind = 'page' AND r.object_key = s.slug AND r.locale = s.locale
                              AND r.baseline AND r.saved_at = s.seeded_at
), originals AS (
    SELECT DISTINCT ON (slug, locale) slug, locale, seeded_at, recorded, snapshot
    FROM images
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
    ORDER BY slug, locale, recorded DESC, audit_id NULLS LAST
)
INSERT INTO editorial_revisions (kind, object_key, locale, saved_at, baseline, snapshot)
SELECT 'page', slug, locale, seeded_at, true, snapshot
FROM originals
WHERE NOT recorded;
