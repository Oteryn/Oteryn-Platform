ALTER TABLE wallet_coin_wire_intents
    ADD COLUMN market_generation text COLLATE "C"
        CHECK (market_generation IS NULL OR (route='market/offers' AND market_generation ~ '^[0-9]{20}$'));
CREATE TRIGGER wallet_coin_wire_intent_market_generation_immutable
    BEFORE UPDATE OF market_generation ON wallet_coin_wire_intents
    FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();

-- A pre-upgrade proof with no generation can replay its committed operation.
-- A fresh effect needs a newly issued, generation-bound operation ID.
ALTER TABLE wallet_market_take_admissions
    ADD COLUMN buyer uuid REFERENCES accounts(id),
    ADD COLUMN inventory_sequence bigint UNIQUE;

UPDATE wallet_market_take_admissions a SET buyer=i.settlement_buyer_id
FROM wallet_coin_wire_intents i
WHERE i.operation_id=a.parent_take_id AND i.route='market/offers'
  AND i.publisher=a.publisher AND i.account_id=a.seller;

UPDATE wallet_market_take_admissions
SET inventory_sequence=nextval(pg_get_serial_sequence('wallet_market_inventory','inventory_sequence'))
WHERE reservation_id IS NOT NULL;

ALTER TABLE wallet_market_take_admissions ADD CHECK ((inventory_sequence IS NULL) = (reservation_id IS NULL));
CREATE TRIGGER wallet_market_take_recovery_binding_immutable
    BEFORE UPDATE OF buyer ON wallet_market_take_admissions
    FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();
CREATE TRIGGER wallet_market_take_commit_immutable
    BEFORE UPDATE OF reservation_id,inventory_sequence ON wallet_market_take_admissions
    FOR EACH ROW WHEN (OLD.reservation_id IS NOT NULL) EXECUTE FUNCTION wallet_reject_rewrite();
CREATE INDEX wallet_market_take_inventory_page
    ON wallet_market_take_admissions(publisher, inventory_sequence) WHERE reservation_id IS NOT NULL;

-- Store also records terminal answers without a Wallet operation. Its writer
-- already holds the same operation advisory lock as the inventory writer.
CREATE FUNCTION wallet_reject_market_store_claim() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (SELECT FROM wallet_market_inventory WHERE operation_id=NEW.purchase_request_id)
       OR EXISTS (SELECT FROM wallet_market_take_admissions WHERE parent_take_id=NEW.purchase_request_id)
    THEN
        RAISE EXCEPTION 'operation ID belongs to market inventory' USING ERRCODE='23505';
    END IF;
    RETURN NEW;
END
$$;
CREATE TRIGGER store_purchase_market_claim
    BEFORE INSERT ON store_purchase_requests
    FOR EACH ROW EXECUTE FUNCTION wallet_reject_market_store_claim();
