-- NULL marks revisions saved before bindings were recorded. An empty string
-- records an explicit unbound revision. Existing append-only rows stay intact.
ALTER TABLE wiki_revisions ADD COLUMN entity_binding text;
