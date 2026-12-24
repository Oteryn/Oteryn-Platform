-- Two seeded answers named values that can change: the vocation is not always chosen
-- at creation, and the auction page shows the commission that applies. An edition that
-- staff have saved, or whose text differs, stays as it is.
CREATE TEMP TABLE faq_rewording ON COMMIT DROP AS
SELECT e.page_id, e.locale, p.slug, replace(e.body, r.old, r.new) AS body
FROM (VALUES
    ('faq-character-create', 'en',
     'then choose a name, sex, vocation and world.',
     'then choose a name, sex and world. Depending on the world, you choose the vocation there or later in the game.'),
    ('faq-character-create', 'pl',
     'a następnie wybierz imię, płeć, profesję i świat.',
     'a następnie wybierz imię, płeć i świat. Zależnie od świata profesję wybierasz od razu albo później w grze.'),
    ('faq-bazaar-sell', 'en',
     'The commission is 10% for sales in coins and 2.5% for sales in gold.',
     'The auction page shows the commission before you confirm.'),
    ('faq-bazaar-sell', 'pl',
     'Prowizja wynosi 10% przy sprzedaży za coiny i 2,5% przy sprzedaży za złoto.',
     'Wysokość prowizji zobaczysz na stronie aukcji przed potwierdzeniem.')
) AS r(slug, locale, old, new)
JOIN pages p ON p.slug = r.slug
JOIN editorial_pages e ON e.page_id = p.id AND e.locale = r.locale
WHERE strpos(e.body, r.old) > 0
  AND NOT EXISTS (
      SELECT FROM editorial_revisions h
      WHERE h.kind = 'page' AND h.object_key = r.slug AND NOT h.baseline);

-- A page changes in both languages or not at all, so the translation stays current.
DELETE FROM faq_rewording w
WHERE (SELECT count(*) FROM faq_rewording o WHERE o.page_id = w.page_id) <> 2;

UPDATE editorial_pages e
SET body = w.body, revision = nextval('editorial_page_revision_seq'),
    updated_at = greatest(clock_timestamp(), e.updated_at + interval '1 microsecond')
FROM faq_rewording w
WHERE e.page_id = w.page_id AND e.locale = w.locale;

UPDATE editorial_pages e
SET source_revision = en.revision
FROM editorial_pages en
WHERE en.page_id = e.page_id AND en.locale = 'en' AND e.locale = 'pl'
  AND e.page_id IN (SELECT page_id FROM faq_rewording);

-- The earlier text stays in the history; this records the new one next to it.
INSERT INTO editorial_revisions (kind, object_key, locale, saved_at, baseline, snapshot)
SELECT 'page', w.slug, w.locale, e.updated_at, true, to_jsonb(e)
FROM faq_rewording w
JOIN editorial_pages e ON e.page_id = w.page_id AND e.locale = w.locale;
