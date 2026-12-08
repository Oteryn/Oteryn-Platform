CREATE FUNCTION admin_control_revoke_authority(
    principal_id uuid, browser_session_id uuid, session_hash_before bytea, invalidate_recovery boolean
) RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    authorization_ids uuid[];
    revoked timestamptz := clock_timestamp();
BEGIN
    IF invalidate_recovery THEN
        SELECT array_agg(id) INTO authorization_ids FROM (
            SELECT id FROM admin_control_recovery_authorizations
            WHERE admin_id=principal_id
              AND (browser_session_id IS NULL OR session_id=browser_session_id)
            ORDER BY id FOR UPDATE
        ) AS authorizations;
    END IF;

    WITH invalidated AS (
        UPDATE admin_control_replay_grants
        SET revoked_at=revoked
        WHERE principal=principal_id AND revoked_at IS NULL
          AND (session_hash_before IS NULL OR session_hash=session_hash_before)
        RETURNING environment, dispatch_ref
    )
    UPDATE admin_control_publisher_grants p
    SET revoked_at=revoked
    WHERE p.revoked_at IS NULL AND (
        p.authorization_id=ANY(authorization_ids)
        OR (p.environment,p.dispatch_ref) IN (SELECT environment,dispatch_ref FROM invalidated)
    );

    DELETE FROM admin_control_recovery_authorizations WHERE id=ANY(authorization_ids);
END
$$;

CREATE FUNCTION admin_control_revoke_session_authority() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP='DELETE' THEN
        IF OLD.account_id IS NOT NULL THEN
            PERFORM admin_control_revoke_authority(OLD.account_id, OLD.session_id, OLD.id_hash, true);
        END IF;
        RETURN OLD;
    END IF;

    IF OLD.account_id IS NULL THEN
        RETURN NEW;
    END IF;

    IF OLD.account_id IS DISTINCT FROM NEW.account_id
       OR OLD.authorization_generation IS DISTINCT FROM NEW.authorization_generation
       OR (OLD.data->>'mfa_grant') IS DISTINCT FROM (NEW.data->>'mfa_grant') THEN
        PERFORM admin_control_revoke_authority(OLD.account_id, OLD.session_id, OLD.id_hash, true);
    ELSIF OLD.id_hash IS DISTINCT FROM NEW.id_hash THEN
        PERFORM admin_control_revoke_authority(OLD.account_id, OLD.session_id, OLD.id_hash, false);
    END IF;
    RETURN NEW;
END
$$;

CREATE TRIGGER admin_control_session_authority
BEFORE DELETE OR UPDATE OF account_id, authorization_generation, data, id_hash ON web_sessions
FOR EACH ROW EXECUTE FUNCTION admin_control_revoke_session_authority();

CREATE FUNCTION admin_control_revoke_account_authority() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM admin_control_revoke_authority(NEW.id, NULL, NULL, true);
    RETURN NEW;
END
$$;

CREATE TRIGGER admin_control_account_authority
AFTER UPDATE ON accounts
FOR EACH ROW WHEN (
    OLD.native_security_generation IS DISTINCT FROM NEW.native_security_generation
    OR OLD.status IS DISTINCT FROM NEW.status
    OR OLD.email_verified_at IS DISTINCT FROM NEW.email_verified_at
) EXECUTE FUNCTION admin_control_revoke_account_authority();
