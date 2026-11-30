-- Existing delivery intents retain their original v1 bytes and route.
ALTER TABLE store_operations
    ADD COLUMN contract_version smallint NOT NULL DEFAULT 1 CHECK (contract_version IN (1, 2));

CREATE TRIGGER store_operations_version_immutable
    BEFORE UPDATE OF contract_version ON store_operations
    FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();

ALTER TABLE store_purchase_requests
    DROP CONSTRAINT store_purchase_requests_result_check,
    ADD CONSTRAINT store_purchase_requests_result_check CHECK (result IN (
        'ACCEPTED', 'INSUFFICIENT_BALANCE', 'STALE_QUOTE', 'OFFER_UNAVAILABLE',
        'ACCOUNT_RESTRICTED', 'PURCHASE_DISABLED', 'coins_pending_maturity', 'outgoing_recovery_hold'
    ));
