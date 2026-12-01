-- Preserve editions inserted after the original history backfill.
INSERT INTO editorial_revisions (kind, object_key, locale, saved_at, baseline, snapshot)
SELECT 'page', p.slug, e.locale, e.updated_at, true, to_jsonb(e)
FROM editorial_pages e
JOIN pages p ON p.id = e.page_id
WHERE p.slug NOT IN ('terms-of-service', 'privacy-policy', 'cookie-policy')
  AND NOT EXISTS (
      SELECT 1 FROM editorial_revisions r
      WHERE r.kind = 'page' AND r.object_key = p.slug AND r.locale = e.locale
  );
