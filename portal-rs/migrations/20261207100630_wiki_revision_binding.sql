-- NULL marks existing revisions whose binding was never recorded.
-- An empty string records an explicitly unbound revision.
ALTER TABLE wiki_revisions ADD COLUMN entity_binding text;
