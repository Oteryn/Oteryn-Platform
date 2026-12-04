-- Recover the original seeded editions from the first staff mutation per locale.
-- Keep any later baseline snapshots intact because revision history is append-only.
WITH onboarding AS (
    SELECT id, slug, created_at
    FROM pages
    WHERE slug IN ('getting-started', 'rules', 'server-information', 'support', 'report-a-bug',
                   'faq-account-access', 'faq-client-download', 'faq-ticket-replies')
), first_edits AS (
    SELECT DISTINCT ON (p.slug, language.locale)
           p.id, p.slug, p.created_at, language.locale,
           CASE WHEN a.action = 'cms.page.scheduled' THEN a.before -> language.locale
                ELSE a.before END AS snapshot
    FROM onboarding p
    JOIN audit_log a ON a.target = p.slug AND a.created_at >= p.created_at
    CROSS JOIN (VALUES ('en'), ('pl')) AS language(locale)
    WHERE a.action = 'cms.page.scheduled'
       OR (a.action IN ('cms.page.saved', 'cms.page.deleted', 'cms.page.restored')
           AND COALESCE(a.before->>'locale', a.after->>'locale') = language.locale)
    ORDER BY p.slug, language.locale, a.id
)
INSERT INTO editorial_revisions (kind, object_key, locale, saved_at, baseline, snapshot)
SELECT 'page', e.slug, e.locale, e.created_at, true, e.snapshot
FROM first_edits e
WHERE e.snapshot->>'page_id' = e.id::text
  AND e.snapshot->>'locale' = e.locale
  AND NOT EXISTS (
      SELECT 1
      FROM (VALUES (e.snapshot->>'created_at'), (e.snapshot->>'updated_at'),
                   (e.snapshot->>'published_at')) AS dates(value)
      WHERE (CASE WHEN pg_input_is_valid(dates.value, 'timestamptz')
                  THEN dates.value::timestamptz END) IS DISTINCT FROM e.created_at
  )
  AND NOT EXISTS (
      SELECT 1 FROM editorial_revisions r
      WHERE r.kind = 'page' AND r.object_key = e.slug AND r.locale = e.locale AND r.baseline
        AND r.saved_at = e.created_at AND r.snapshot->>'page_id' = e.id::text
  );
