-- Keep attempt_ref, ticket hash, request digest and signing input intact.
-- The staging issuer checks expires_at_ms before re-signing. Close that
-- replay window on a generation change even before the issuer has its
-- own generation check. Zero is already expired for the issuer clock.
CREATE OR REPLACE FUNCTION invalidate_mfa_credentials() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.password_hash IS DISTINCT FROM OLD.password_hash OR NEW.status IS DISTINCT FROM OLD.status
       OR NEW.email IS DISTINCT FROM OLD.email OR NEW.login_mfa_required IS DISTINCT FROM OLD.login_mfa_required THEN
        DELETE FROM account_mfa_tokens WHERE account_id=NEW.id;
        DELETE FROM web_sessions WHERE account_id=NEW.id;
    END IF;
    IF NEW.native_security_generation IS DISTINCT FROM OLD.native_security_generation THEN
        UPDATE native_admissions SET expires_at_ms=0,updated_at=clock_timestamp()
        WHERE account_id=NEW.id AND expires_at_ms>0;
    END IF;
    RETURN NEW;
END;
$$;
