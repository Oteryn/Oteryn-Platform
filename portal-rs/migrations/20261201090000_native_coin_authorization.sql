ALTER TABLE wallet_coin_wire_intents
    DROP CONSTRAINT wallet_coin_wire_intents_route_check,
    ADD CHECK (route IN ('transfers','market/offers','market/settlements','store/purchases')),
    ADD COLUMN settlement_buyer_id uuid REFERENCES accounts(id),
    ADD COLUMN native_factor text CHECK (native_factor IN ('none','email','totp')),
    ADD COLUMN confirmation_digest bytea CHECK (octet_length(confirmation_digest) = 32),
    ADD COLUMN confirmed_at timestamptz,
    ADD CHECK (settlement_buyer_id IS NULL OR route = 'market/offers'),
    ADD CHECK (confirmation_digest IS NULL OR (native_factor = 'email' AND confirmed_at IS NULL)),
    ADD CHECK (native_factor IS NULL OR session_id IS NOT NULL);

CREATE TRIGGER wallet_coin_wire_intent_scope_immutable
    BEFORE UPDATE OF settlement_buyer_id, native_factor ON wallet_coin_wire_intents
    FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();

-- Older binaries interpret every row in wallet_coin_wire_operations as v2.
CREATE TABLE wallet_coin_wire_v1_operations (
    operation_id uuid PRIMARY KEY REFERENCES wallet_operations(id),
    version smallint NOT NULL CHECK (version = 1),
    route text NOT NULL CHECK (route IN ('transfers','market/offers','market/settlements','market/cancellations')),
    publisher bytea NOT NULL CHECK (octet_length(publisher) BETWEEN 3 AND 130),
    request_digest bytea NOT NULL CHECK (octet_length(request_digest) = 32),
    receipt bytea NOT NULL CHECK (octet_length(receipt) BETWEEN 1 AND 2018)
);
CREATE TRIGGER wallet_coin_wire_v1_operations_immutable
    BEFORE UPDATE OR DELETE OR TRUNCATE ON wallet_coin_wire_v1_operations
    FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();

CREATE TABLE wallet_native_intent_limits (
    account_id uuid PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
    window_at timestamptz NOT NULL,
    attempts integer NOT NULL CHECK (attempts BETWEEN 1 AND 30)
);
