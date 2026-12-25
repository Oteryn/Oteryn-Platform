-- Existing descriptions remain the default for both editions.
ALTER TABLE media
    ADD COLUMN alt_text_pl text CHECK (length(btrim(alt_text_pl)) BETWEEN 1 AND 500),
    ADD COLUMN decorative_en boolean NOT NULL DEFAULT false,
    ADD COLUMN decorative_pl boolean NOT NULL DEFAULT false;
