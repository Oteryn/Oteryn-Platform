ALTER TABLE bazaar_listings
    ADD COLUMN listing_deposit_tc bigint NOT NULL DEFAULT 0 CHECK (listing_deposit_tc >= 0),
    ADD COLUMN listing_deposit_waived boolean NOT NULL DEFAULT false,
    ADD CONSTRAINT bazaar_listing_deposit_character
        CHECK ((kind = 'character' OR (listing_deposit_tc = 0 AND NOT listing_deposit_waived))
               AND (NOT listing_deposit_waived OR listing_deposit_tc = 0));

CREATE INDEX bazaar_character_listing_owner ON bazaar_listings (owner) WHERE kind = 'character';
