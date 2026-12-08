ALTER TABLE account_badge_selections
    ADD COLUMN version bigint NOT NULL DEFAULT 0 CHECK (version >= 0);
