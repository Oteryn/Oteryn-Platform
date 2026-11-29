-- A successful wire operation is owned by its original route and publisher.
-- An absent row belongs to the historical Wallet/legacy wire namespace.
CREATE TABLE wallet_coin_wire_operations (
    operation_id uuid PRIMARY KEY REFERENCES wallet_operations(id),
    version smallint NOT NULL CHECK (version = 2),
    route text NOT NULL CHECK (route IN ('transfers','market/offers','market/settlements','market/cancellations')),
    publisher bytea NOT NULL CHECK (octet_length(publisher) BETWEEN 3 AND 130),
    request_digest bytea NOT NULL CHECK (octet_length(request_digest) = 32),
    receipt bytea NOT NULL CHECK (octet_length(receipt) BETWEEN 1 AND 2018)
);
CREATE TRIGGER wallet_coin_wire_operations_immutable
    BEFORE UPDATE OR DELETE OR TRUNCATE ON wallet_coin_wire_operations
    FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();

-- Written only by the trusted Platform authorization and market-admission
-- producers. A Game request can present a binding but cannot create one.
CREATE TABLE wallet_coin_wire_intents (
    operation_id uuid PRIMARY KEY,
    intent_id uuid NOT NULL UNIQUE,
    route text NOT NULL CHECK (route IN ('transfers','market/offers','market/settlements')),
    publisher bytea NOT NULL CHECK (octet_length(publisher) BETWEEN 3 AND 130),
    account_id uuid NOT NULL REFERENCES accounts(id),
    security_generation bigint NOT NULL CHECK (security_generation > 0),
    session_id uuid,
    request_digest bytea NOT NULL CHECK (octet_length(request_digest) = 32),
    expires_at timestamptz NOT NULL,
    consumed_at timestamptz,
    CHECK ((session_id IS NULL) = (route = 'market/settlements'))
);
CREATE INDEX wallet_coin_wire_intents_account ON wallet_coin_wire_intents(account_id);
CREATE TRIGGER wallet_coin_wire_intents_retained
    BEFORE UPDATE OF operation_id, intent_id, route, publisher, account_id, security_generation,
        session_id, request_digest, expires_at OR DELETE OR TRUNCATE ON wallet_coin_wire_intents
    FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();

-- A legacy operation committed during maturity rollout may have a protected
-- balance snapshot. Remember that its wire response was unavailable, including
-- after the coins mature. Pre-cutover receipts have no row here.
CREATE TABLE wallet_coin_legacy_unavailable (
    operation_id uuid PRIMARY KEY REFERENCES wallet_operations(id)
);
CREATE TRIGGER wallet_coin_legacy_unavailable_immutable
    BEFORE UPDATE OR DELETE OR TRUNCATE ON wallet_coin_legacy_unavailable
    FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();
