-- Older returns can have several causes. Leave their origin unknown.
ALTER TABLE bazaar_authority_assets ADD COLUMN close_reason text
    CHECK (close_reason IN ('unsold', 'owner_cancel'));
