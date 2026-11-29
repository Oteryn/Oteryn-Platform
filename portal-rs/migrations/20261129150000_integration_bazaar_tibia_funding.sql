ALTER TYPE bazaar_state ADD VALUE 'annulled';

ALTER TABLE bazaar_listings ADD COLUMN tibia_funding boolean NOT NULL DEFAULT false,
    ADD CHECK (NOT tibia_funding OR (kind='character' AND form='auction' AND currency='coins'));

CREATE TABLE bazaar_auction_payment_windows (
    listing_id uuid PRIMARY KEY REFERENCES bazaar_listings(id),
    buyer uuid NOT NULL,
    reservation uuid NOT NULL,
    price bigint NOT NULL CHECK (price > 0),
    original_reserve bigint NOT NULL CHECK (original_reserve > 0),
    deadline timestamptz NOT NULL,
    forfeit_key uuid NOT NULL UNIQUE
);

CREATE TRIGGER bazaar_auction_payment_windows_immutable BEFORE UPDATE OR DELETE OR TRUNCATE
ON bazaar_auction_payment_windows FOR EACH STATEMENT EXECUTE FUNCTION bazaar_append_only();

CREATE TABLE bazaar_auction_annulments (
    listing_id uuid PRIMARY KEY REFERENCES bazaar_auction_payment_windows(listing_id),
    disposition text NOT NULL DEFAULT 'ANNULLED' CHECK (disposition='ANNULLED'),
    forfeited bigint NOT NULL CHECK (forfeited > 0),
    forfeit_operation uuid NOT NULL UNIQUE REFERENCES wallet_operations(id),
    refund_operation uuid UNIQUE REFERENCES wallet_operations(id),
    no_refund_reason text,
    return_operation uuid NOT NULL UNIQUE,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    CHECK ((refund_operation IS NOT NULL AND no_refund_reason IS NULL)
        OR (refund_operation IS NULL AND no_refund_reason IS NOT DISTINCT FROM 'zero_listing_deposit'))
);

CREATE TRIGGER bazaar_auction_annulments_immutable BEFORE UPDATE OR DELETE OR TRUNCATE
ON bazaar_auction_annulments FOR EACH STATEMENT EXECUTE FUNCTION bazaar_append_only();

-- The nil UUID identifies the internal house sink and cannot be a Wallet customer.
INSERT INTO wallet_accounts(account_id) VALUES ('00000000-0000-0000-0000-000000000000');

CREATE OR REPLACE FUNCTION bazaar_state_guard() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.state <> OLD.state AND NOT (
        (OLD.state = 'draft' AND NEW.state IN ('active', 'cancelled')) OR
        (OLD.state = 'active' AND NEW.state IN ('matched', 'awaiting_delivery', 'cancelled', 'expired')) OR
        (OLD.state = 'matched' AND NEW.state = 'awaiting_delivery') OR
        (OLD.state = 'awaiting_delivery' AND NEW.state = 'completed') OR
        (OLD.state = 'awaiting_delivery' AND NEW.state = 'cancelled'
            AND EXISTS (SELECT 1 FROM bazaar_authority_compensations c WHERE c.listing_id=OLD.id)) OR
        (OLD.tibia_funding AND OLD.state = 'active' AND NEW.state::text = 'annulled'
            AND EXISTS (SELECT 1 FROM bazaar_auction_annulments a WHERE a.listing_id=OLD.id))
    ) THEN
        RAISE EXCEPTION 'illegal bazaar transition';
    END IF;
    RETURN NEW;
END;
$$;

-- Check at transaction completion, including time spent blocked on Wallet locks.
CREATE FUNCTION bazaar_check_payment_deadline() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (
        SELECT 1 FROM bazaar_auction_payment_windows p
        WHERE p.listing_id=NEW.listing_id AND p.deadline<=clock_timestamp()
    ) THEN
        RAISE EXCEPTION 'bazaar payment deadline elapsed' USING ERRCODE='PBA01';
    END IF;
    RETURN NULL;
END;
$$;
CREATE CONSTRAINT TRIGGER bazaar_payment_deadline
AFTER INSERT ON bazaar_settlements DEFERRABLE INITIALLY DEFERRED
FOR EACH ROW EXECUTE FUNCTION bazaar_check_payment_deadline();
