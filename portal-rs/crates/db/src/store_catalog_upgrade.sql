-- This preparation and SQLx's migration run share one transaction. Only the
-- currency projection is staged. Canonical bytes and foreign keys stay intact.
CREATE TEMP TABLE legacy_store_offer_currency ON COMMIT DROP AS
    SELECT catalog_revision, offer_key, currency FROM store_offers WHERE currency <> 'COINS';
ALTER TABLE store_offers DISABLE TRIGGER store_offers_immutable;
UPDATE store_offers o SET currency='COINS'
FROM legacy_store_offer_currency legacy
WHERE (o.catalog_revision,o.offer_key)=(legacy.catalog_revision,legacy.offer_key);
ALTER TABLE store_offers ENABLE TRIGGER store_offers_immutable;
