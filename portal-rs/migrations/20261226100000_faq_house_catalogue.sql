-- Update the original pair together, preserving any staff changes in either language.
WITH wording(locale, original, replacement) AS (
    VALUES
        ('en', 'Choose a free house in the [house list](/en/houses) and enter your highest bid. That amount',
         'The [house list](/en/houses) shows houses and auction information. Your maximum bid'),
        ('pl', 'Wybierz wolny dom na [liście domów](/pl/houses) i podaj najwyższą ofertę. Ta kwota',
         'Na [liście domów](/pl/houses) znajdziesz domy i informacje o aukcjach. Kwota maksymalnej oferty')
), originals AS (
    SELECT p.id, p.slug, e.locale, replace(e.body, w.original, w.replacement) AS body
    FROM pages p
    JOIN editorial_pages e ON e.page_id = p.id
    JOIN wording w ON w.locale = e.locale
    WHERE p.slug = 'faq-game-house-get' AND strpos(e.body, w.original) > 0
      AND EXISTS (
          SELECT FROM editorial_revisions r
          WHERE r.kind = 'page' AND r.object_key = p.slug AND r.locale = e.locale
            AND r.baseline AND r.snapshot = to_jsonb(e))
      AND NOT EXISTS (
          SELECT FROM editorial_revisions r
          WHERE r.kind = 'page' AND r.object_key = p.slug AND NOT r.baseline)
), paired AS (
    SELECT id, nextval('editorial_page_revision_seq') AS english_revision
    FROM originals GROUP BY id HAVING count(*) = 2
), updated AS (
    UPDATE editorial_pages e
    SET body = o.body,
        revision = CASE WHEN e.locale = 'en' THEN p.english_revision
                        ELSE nextval('editorial_page_revision_seq') END,
        source_revision = CASE WHEN e.locale = 'pl' THEN p.english_revision ELSE e.source_revision END,
        updated_at = greatest(clock_timestamp(), e.updated_at + interval '1 microsecond')
    FROM originals o JOIN paired p ON p.id = o.id
    WHERE e.page_id = o.id AND e.locale = o.locale
    RETURNING o.slug, e.locale, e.updated_at, to_jsonb(e) AS snapshot
)
INSERT INTO editorial_revisions (kind, object_key, locale, saved_at, baseline, snapshot)
SELECT 'page', slug, locale, updated_at, true, snapshot FROM updated;
