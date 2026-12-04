-- Recover the initial onboarding edition from the first staff mutation's
-- before image when an edit preceded the live-row baseline backfill.
WITH onboarding AS (
    SELECT id, slug, created_at
    FROM pages
    WHERE slug IN ('getting-started', 'rules', 'server-information', 'support', 'report-a-bug',
                   'faq-account-access', 'faq-client-download', 'faq-ticket-replies')
), edits AS MATERIALIZED (
    SELECT a.id, a.target, a.action, a.before, a.after->>'locale' AS locale
    FROM audit_log a
    JOIN onboarding p ON a.target = p.slug AND a.created_at >= p.created_at
    WHERE a.action IN ('cms.page.saved', 'cms.page.deleted', 'cms.page.restored', 'cms.page.scheduled')
), first_edits AS (
    SELECT DISTINCT ON (p.slug, language.locale)
           p.id, p.slug, p.created_at, language.locale,
           CASE WHEN a.action = 'cms.page.scheduled' THEN a.before -> language.locale
                ELSE a.before END AS snapshot
    FROM onboarding p
    JOIN edits a ON a.target = p.slug
    CROSS JOIN (VALUES ('en'), ('pl')) AS language(locale)
    WHERE a.action = 'cms.page.scheduled' OR a.locale = language.locale
    ORDER BY p.slug, language.locale, a.id
)
INSERT INTO editorial_revisions (kind, object_key, locale, saved_at, baseline, snapshot)
SELECT 'page', e.slug, e.locale, e.created_at, true, e.snapshot
FROM first_edits e
WHERE e.snapshot->>'page_id' = e.id::text
  AND e.snapshot->>'locale' = e.locale
  AND (e.snapshot->>'created_at')::timestamptz = e.created_at
  AND e.snapshot->>'created_at' = e.snapshot->>'updated_at'
  AND e.snapshot->>'created_at' = e.snapshot->>'published_at'
  AND NOT EXISTS (
      SELECT 1 FROM editorial_revisions r
      WHERE r.kind = 'page' AND r.object_key = e.slug AND r.locale = e.locale AND r.baseline
  );
