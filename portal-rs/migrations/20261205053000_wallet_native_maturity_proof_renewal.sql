-- The operation binding stays immutable. Renew only the proof of an expired
-- native gift or SELL that recorded an unconsumed maturity refusal.
DROP TRIGGER wallet_coin_wire_intents_retained ON wallet_coin_wire_intents;
CREATE TRIGGER wallet_coin_wire_intents_retained
    BEFORE UPDATE OF operation_id, route, publisher, account_id, security_generation,
        session_id OR DELETE OR TRUNCATE ON wallet_coin_wire_intents
    FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();

CREATE FUNCTION wallet_check_maturity_proof_renewal() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF OLD.route NOT IN ('transfers','market/offers') OR OLD.native_factor IS NULL
        OR OLD.consumed_at IS NOT NULL OR NEW.consumed_at IS NOT NULL
        OR OLD.maturity_eligible_at IS NULL
        OR (NEW.maturity_transferable, NEW.maturity_eligible_at)
            IS DISTINCT FROM (OLD.maturity_transferable, OLD.maturity_eligible_at)
        OR OLD.expires_at > clock_timestamp() OR NEW.expires_at <= clock_timestamp()
        OR NEW.intent_id = OLD.intent_id OR NEW.request_digest = OLD.request_digest
        OR (NEW.confirmed_at IS NOT NULL) <> (OLD.native_factor = 'none')
    THEN
        RAISE EXCEPTION 'wallet maturity proof renewal refused' USING ERRCODE = '23514';
    END IF;
    RETURN NEW;
END
$$;
CREATE TRIGGER wallet_coin_wire_intent_renewal
    BEFORE UPDATE OF intent_id, request_digest, expires_at ON wallet_coin_wire_intents
    FOR EACH ROW EXECUTE FUNCTION wallet_check_maturity_proof_renewal();
