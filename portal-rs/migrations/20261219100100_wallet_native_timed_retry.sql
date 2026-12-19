-- Recovery refusals can authorize a retry without changing the retained
-- maturity result on the operation lookup route.
ALTER TABLE wallet_coin_wire_intents ADD COLUMN recovery_retry_at timestamptz;

DROP TRIGGER wallet_coin_wire_intents_retained ON wallet_coin_wire_intents;
CREATE TRIGGER wallet_coin_wire_intents_retained
    BEFORE UPDATE OF operation_id, route, publisher, account_id, security_generation
        OR DELETE OR TRUNCATE ON wallet_coin_wire_intents
    FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();

DROP TRIGGER wallet_coin_wire_intent_scope_immutable ON wallet_coin_wire_intents;
CREATE TRIGGER wallet_coin_wire_intent_scope_immutable
    BEFORE UPDATE OF settlement_buyer_id ON wallet_coin_wire_intents
    FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();

CREATE OR REPLACE FUNCTION wallet_check_maturity_proof_renewal() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF OLD.route NOT IN ('transfers','market/offers') OR OLD.native_factor IS NULL
        OR NEW.native_factor IS NULL
        OR OLD.consumed_at IS NOT NULL OR NEW.consumed_at IS NOT NULL
        OR EXISTS (SELECT FROM wallet_operations w WHERE w.id=OLD.operation_id)
        OR (OLD.maturity_eligible_at IS NULL AND OLD.recovery_retry_at IS NULL)
        OR (NEW.maturity_transferable, NEW.maturity_eligible_at, NEW.recovery_retry_at)
            IS DISTINCT FROM (OLD.maturity_transferable, OLD.maturity_eligible_at, OLD.recovery_retry_at)
        OR NEW.expires_at <= clock_timestamp()
        OR NEW.intent_id = OLD.intent_id OR NEW.request_digest = OLD.request_digest
        OR (NEW.confirmed_at IS NOT NULL) <> (NEW.native_factor = 'none')
        OR (NEW.confirmation_digest IS NOT NULL) <> (NEW.native_factor = 'email')
        OR (NEW.session_id = OLD.session_id AND OLD.expires_at > clock_timestamp())
        OR (NEW.session_id <> OLD.session_id AND EXISTS (
            SELECT FROM oauth_token_families f JOIN accounts a ON a.id=f.account_id
            WHERE f.id=OLD.session_id AND a.id=OLD.account_id
              AND f.revoked_at IS NULL AND f.expires_at>clock_timestamp()
              AND f.native_generation=a.native_security_generation
              AND f.game_generation=a.game_auth_generation
        ))
    THEN
        RAISE EXCEPTION 'wallet timed proof renewal refused' USING ERRCODE = '23514';
    END IF;
    RETURN NEW;
END
$$;

DROP TRIGGER wallet_coin_wire_intent_renewal ON wallet_coin_wire_intents;
CREATE TRIGGER wallet_coin_wire_intent_renewal
    BEFORE UPDATE OF intent_id, request_digest, expires_at, session_id, native_factor
    ON wallet_coin_wire_intents
    FOR EACH ROW EXECUTE FUNCTION wallet_check_maturity_proof_renewal();
