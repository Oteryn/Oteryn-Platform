-- Restore the immutable historical currency projection for an upgrade from
-- before the COINS-only constraint. A NOT VALID check still checks new rows.
DO $$
BEGIN
    IF to_regclass('pg_temp.legacy_store_offer_currency') IS NOT NULL THEN
        ALTER TABLE store_offers DROP CONSTRAINT store_offers_currency_check;
        ALTER TABLE store_offers DISABLE TRIGGER store_offers_immutable;
        UPDATE store_offers o SET currency=legacy.currency
        FROM pg_temp.legacy_store_offer_currency legacy
        WHERE (o.catalog_revision,o.offer_key)=(legacy.catalog_revision,legacy.offer_key);
        ALTER TABLE store_offers ENABLE TRIGGER store_offers_immutable;
        ALTER TABLE store_offers ADD CONSTRAINT store_offers_currency_check
            CHECK (currency = 'COINS') NOT VALID;

        -- Stop serving a historical active revision, retaining activation history.
        UPDATE store_active_catalog c SET catalog_revision=NULL, activated_by=NULL, updated_at=now()
        WHERE EXISTS (SELECT FROM pg_temp.legacy_store_offer_currency legacy
                      WHERE legacy.catalog_revision=c.catalog_revision);
    END IF;
END;
$$;

CREATE FUNCTION store_reject_legacy_catalog_activation() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (SELECT FROM store_offers
               WHERE catalog_revision=NEW.catalog_revision AND currency<>'COINS') THEN
        RAISE EXCEPTION 'Store active catalogue must be quoted in COINS';
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER store_active_catalog_coins_only
    BEFORE INSERT OR UPDATE OF catalog_revision ON store_active_catalog
    FOR EACH ROW EXECUTE FUNCTION store_reject_legacy_catalog_activation();
