-- Serialize the transition with market fence, reopen and settlement transactions.
LOCK TABLE wallet_market_scopes IN EXCLUSIVE MODE;

-- Offer proofs issued before generation was recorded require a new operation
-- ID. Committed offers still replay using their original proof and receipt.
ALTER TABLE wallet_coin_wire_intents ADD COLUMN market_generation text COLLATE "C";
CREATE TRIGGER wallet_coin_wire_intent_generation_immutable
    BEFORE UPDATE OF market_generation ON wallet_coin_wire_intents
    FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();

ALTER TABLE wallet_market_take_admissions
    ADD COLUMN buyer uuid REFERENCES accounts(id) CHECK (buyer<>seller),
    ADD COLUMN inventory_sequence bigint;
UPDATE wallet_market_take_admissions a
SET buyer=i.settlement_buyer_id
FROM wallet_coin_wire_intents i
WHERE i.operation_id=a.parent_take_id AND i.route='market/offers'
  AND i.publisher=a.publisher AND i.account_id=a.seller AND i.settlement_buyer_id<>a.seller;
CREATE TRIGGER wallet_market_take_buyer_immutable
    BEFORE UPDATE OF buyer ON wallet_market_take_admissions
    FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();
UPDATE wallet_market_take_admissions
SET inventory_sequence=nextval('wallet_market_inventory_inventory_sequence_seq')
WHERE reservation_id IS NOT NULL;
ALTER TABLE wallet_market_take_admissions ADD CHECK
    ((reservation_id IS NULL) = (inventory_sequence IS NULL));
CREATE UNIQUE INDEX wallet_market_take_sequence ON wallet_market_take_admissions(inventory_sequence);
CREATE TRIGGER wallet_market_take_commit_immutable
    BEFORE UPDATE OF reservation_id, inventory_sequence ON wallet_market_take_admissions
    FOR EACH ROW WHEN (OLD.reservation_id IS NOT NULL) EXECUTE FUNCTION wallet_reject_rewrite();

-- Historical receipts have no gold intent. Enumerate them until Game supplies
-- the exact historical binding and the ordinary reconciliation protocol takes over.
CREATE TABLE wallet_market_historical_receipts (
    operation_id uuid PRIMARY KEY REFERENCES wallet_operations,
    publisher bytea NOT NULL,
    inventory_sequence bigint NOT NULL DEFAULT nextval('wallet_market_inventory_inventory_sequence_seq'),
    UNIQUE (inventory_sequence)
);
CREATE INDEX wallet_market_historical_publisher ON wallet_market_historical_receipts(publisher,inventory_sequence);
CREATE TRIGGER wallet_market_historical_receipts_immutable
    BEFORE UPDATE OR DELETE OR TRUNCATE ON wallet_market_historical_receipts
    FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();

INSERT INTO wallet_market_historical_receipts(operation_id,publisher)
SELECT w.operation_id,w.publisher FROM wallet_coin_wire_operations w
WHERE w.route='market/settlements'
  AND NOT EXISTS (SELECT FROM wallet_market_commits c WHERE c.operation_id=w.operation_id)
UNION ALL
SELECT w.operation_id,w.publisher FROM wallet_coin_wire_v1_operations w
WHERE w.route='market/settlements';

-- Keep the original checkpoint request immutable. Newly indexed receipts
-- need derived fences in the publisher's current open generation.
WITH affected AS MATERIALIZED (
    SELECT DISTINCT c.publisher,c.generation,party.account_id
    FROM wallet_market_checkpoints c
    JOIN wallet_market_scopes s USING (publisher,generation)
    JOIN wallet_market_historical_receipts h USING (publisher)
    JOIN wallet_operations o ON o.id=h.operation_id
    CROSS JOIN LATERAL (VALUES (o.account_id),(o.counterparty_id)) party(account_id)
    WHERE c.game_checkpoint_digest IS NULL AND party.account_id IS NOT NULL
), locked_accounts AS MATERIALIZED (
    SELECT w.account_id FROM wallet_accounts w
    WHERE EXISTS (SELECT FROM affected a WHERE a.account_id=w.account_id)
    ORDER BY w.account_id FOR UPDATE
)
INSERT INTO wallet_market_fences(publisher,generation,account_id)
SELECT a.publisher,a.generation,a.account_id
FROM affected a JOIN locked_accounts USING (account_id)
ON CONFLICT DO NOTHING;

CREATE FUNCTION wallet_index_legacy_market_receipt() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO wallet_market_historical_receipts(operation_id,publisher)
    VALUES (NEW.operation_id,NEW.publisher);
    RETURN NEW;
END;
$$;
CREATE TRIGGER wallet_index_legacy_market_receipt
    AFTER INSERT ON wallet_coin_wire_v1_operations FOR EACH ROW
    WHEN (NEW.route='market/settlements')
    EXECUTE FUNCTION wallet_index_legacy_market_receipt();

ALTER TABLE wallet_market_commits DROP CONSTRAINT wallet_market_commits_operation_id_fkey1;
ALTER TABLE wallet_market_commits ADD FOREIGN KEY (operation_id) REFERENCES wallet_operations(id);

CREATE VIEW wallet_market_settlement_receipts AS
SELECT operation_id,publisher,request_digest,receipt,version FROM wallet_coin_wire_operations
WHERE route='market/settlements'
UNION ALL
SELECT operation_id,publisher,request_digest,receipt,version FROM wallet_coin_wire_v1_operations
WHERE route='market/settlements';

-- Wallet and Store share the native advisory key with inventory. Generic
-- Wallet writers can already hold an account lock, so use a nonblocking
-- acquisition here to avoid inverting the key-before-account lock order.
CREATE FUNCTION wallet_check_market_operation_key() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    operation uuid;
    fill wallet_market_inventory%ROWTYPE;
    take wallet_market_take_admissions%ROWTYPE;
BEGIN
    IF TG_TABLE_NAME='wallet_operations' THEN
        operation := NEW.id;
    ELSIF TG_TABLE_NAME='store_purchase_requests' THEN
        operation := NEW.purchase_request_id;
    ELSE
        operation := NEW.operation_id;
    END IF;

    IF NOT pg_try_advisory_xact_lock(hashtextextended(operation::text,431)) THEN
        RAISE EXCEPTION 'wallet operation key is busy' USING ERRCODE='40001';
    END IF;

    -- The original writer already owns committed operation IDs. The normal
    -- Wallet replay path will compare the full payload on its existing row.
    IF TG_TABLE_NAME='wallet_operations' AND EXISTS (
        SELECT FROM wallet_operations WHERE id=operation
    ) THEN
        RETURN NEW;
    END IF;

    SELECT * INTO fill FROM wallet_market_inventory WHERE operation_id=operation;
    SELECT * INTO take FROM wallet_market_take_admissions WHERE parent_take_id=operation;
    IF TG_TABLE_NAME='wallet_operations' THEN
        IF (fill.operation_id IS NOT NULL AND
            (NEW.kind,NEW.account_id,NEW.counterparty_id,NEW.amount,NEW.reference_id)
            IS DISTINCT FROM ('settlement'::text,fill.seller,fill.buyer,fill.coins,fill.reservation_id))
           OR (take.parent_take_id IS NOT NULL AND
            (NEW.kind,NEW.account_id,NEW.amount,NEW.reason)
            IS DISTINCT FROM ('reserve'::text,take.seller,take.coins,'gold-price:' || take.price))
           OR (NEW.kind<>'store_purchase' AND EXISTS (
               SELECT FROM store_purchase_requests WHERE purchase_request_id=operation
           ))
           OR EXISTS (
               SELECT FROM wallet_coin_wire_intents i WHERE i.operation_id=operation AND
               (i.account_id<>NEW.account_id OR i.route<>CASE NEW.kind
                WHEN 'transfer' THEN 'transfers' WHEN 'reserve' THEN 'market/offers'
                WHEN 'settlement' THEN 'market/settlements' WHEN 'store_purchase' THEN 'store/purchases'
                ELSE '' END)
           ) THEN
            RAISE EXCEPTION 'wallet operation key belongs to another admission'
                USING ERRCODE='23505', CONSTRAINT='wallet_market_wallet_claim';
        END IF;
    ELSIF TG_TABLE_NAME='store_purchase_requests' THEN
        IF fill.operation_id IS NOT NULL OR take.parent_take_id IS NOT NULL OR EXISTS (
            SELECT FROM wallet_coin_wire_intents i WHERE i.operation_id=operation AND i.route<>'store/purchases'
        ) OR EXISTS (
            SELECT FROM wallet_operations o WHERE o.id=operation AND o.kind<>'store_purchase'
        ) THEN
            RAISE EXCEPTION 'wallet operation key belongs to another admission' USING ERRCODE='23505';
        END IF;
    ELSE
        IF fill.operation_id IS NOT NULL OR take.parent_take_id IS NOT NULL OR EXISTS (
            SELECT FROM wallet_operations WHERE id=operation
        ) OR EXISTS (
            SELECT FROM store_purchase_requests WHERE purchase_request_id=operation
        ) THEN
            RAISE EXCEPTION 'wallet operation key belongs to another admission' USING ERRCODE='23505';
        END IF;
        IF NEW.route='market/offers' THEN
            SELECT generation INTO NEW.market_generation
            FROM wallet_market_scopes WHERE publisher=NEW.publisher FOR SHARE;
        END IF;
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER wallet_market_wallet_claim BEFORE INSERT ON wallet_operations
    FOR EACH ROW EXECUTE FUNCTION wallet_check_market_operation_key();
CREATE TRIGGER wallet_market_store_claim BEFORE INSERT ON store_purchase_requests
    FOR EACH ROW EXECUTE FUNCTION wallet_check_market_operation_key();
CREATE TRIGGER wallet_market_intent_claim BEFORE INSERT ON wallet_coin_wire_intents
    FOR EACH ROW EXECUTE FUNCTION wallet_check_market_operation_key();
