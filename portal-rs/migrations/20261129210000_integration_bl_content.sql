-- Preserve existing bindings and their constraint. Route-qualified keys that
-- exceed the legacy bound use a wider column, with only one binding per guide.
ALTER TABLE wiki_guides ADD COLUMN entity_key_extended text
    CHECK (entity_key_extended IS NULL OR
           (entity_key IS NULL AND octet_length(entity_key_extended) BETWEEN 257 AND 525));

CREATE INDEX wiki_guides_updated_id ON wiki_guides (updated_at DESC, id);
CREATE INDEX wiki_guides_published_binding ON wiki_guides ((COALESCE(entity_key_extended, entity_key)))
    WHERE status = 'published';
