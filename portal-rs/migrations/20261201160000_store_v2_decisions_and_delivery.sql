ALTER TABLE store_purchase_requests
    DROP CONSTRAINT store_purchase_requests_result_check,
    ADD CHECK (result IN ('ACCEPTED','INSUFFICIENT_BALANCE','STALE_QUOTE','OFFER_UNAVAILABLE',
                          'ACCOUNT_RESTRICTED','PURCHASE_DISABLED',
                          'coins_pending_maturity','outgoing_recovery_hold'));

-- Historical operations keep the version in their committed intent bytes.
ALTER TABLE store_operations
    ADD COLUMN wire_version smallint NOT NULL DEFAULT 1 CHECK (wire_version IN (1,2));

CREATE TRIGGER store_operations_wire_version_immutable BEFORE UPDATE OF wire_version
    ON store_operations FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();
