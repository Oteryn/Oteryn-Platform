-- ENT-6. The migration role owns the entry point. Live role enrollment is separate.
DO $migration$
DECLARE
    platform_schema text := pg_catalog.current_schema();
    ledger_schema text := CASE WHEN platform_schema = 'public' THEN 'entitlement'
        ELSE 'entitlement_' || pg_catalog.md5(platform_schema) END;
    signature text;
BEGIN
    IF NOT EXISTS (SELECT FROM pg_catalog.pg_namespace WHERE nspname = ledger_schema) THEN
        RETURN;
    END IF;

    -- A non-superuser creating a role automatically receives ADMIN OPTION.
    -- The production migrator has no CREATEROLE; its operator can provision this role.
    IF NOT EXISTS (SELECT FROM pg_catalog.pg_roles WHERE rolname = 'oteryn_entitlement_issuer')
        AND EXISTS (SELECT FROM pg_catalog.pg_roles WHERE rolname = current_user AND rolsuper)
    THEN
        BEGIN
            CREATE ROLE oteryn_entitlement_issuer NOLOGIN;
        EXCEPTION WHEN duplicate_object OR unique_violation THEN
            -- The role is cluster-wide and another database may have created it.
            IF NOT EXISTS (SELECT FROM pg_catalog.pg_roles WHERE rolname = 'oteryn_entitlement_issuer') THEN
                RAISE;
            END IF;
        END;
    END IF;

    EXECUTE pg_catalog.replace(pg_catalog.replace($ddl$
CREATE OR REPLACE FUNCTION @ledger@.issue_admin_account_grant(
    p_operation uuid, p_source uuid, p_ordinal bigint, p_account uuid,
    p_product text, p_version text, p_seconds integer, p_starts bigint
)
RETURNS TABLE (
    entitlement_id uuid, revision bigint, effective_from timestamptz, effective_until timestamptz
)
LANGUAGE plpgsql SECURITY DEFINER
SET search_path = pg_catalog, pg_temp
AS $function$
DECLARE
    account_status text;
    policy @ledger@.product_versions%ROWTYPE;
    prior @ledger@.events%ROWTYPE;
    request bytea;
    digest bytea;
    right_id uuid;
    decision timestamptz;
    now_second bigint;
    start_second bigint;
BEGIN
    IF p_operation IS NULL OR p_source IS NULL OR p_account IS NULL
        OR p_ordinal IS NULL OR p_ordinal NOT BETWEEN 0 AND 4294967295
        OR p_product IS NULL OR octet_length(p_product) NOT BETWEEN 1 AND 64
        OR p_version IS NULL OR p_version !~ '^[1-9][0-9]{0,19}$'
        OR p_seconds IS NULL OR p_seconds NOT BETWEEN 1 AND 86400
    THEN
        RAISE EXCEPTION 'invalid entitlement issuance request' USING ERRCODE = '22023';
    END IF;
    IF p_version::numeric > 18446744073709551615 THEN
        RAISE EXCEPTION 'invalid entitlement product version' USING ERRCODE = '22023';
    END IF;

    SELECT a.status INTO account_status FROM @platform@.accounts a
        WHERE a.id = p_account FOR SHARE;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'entitlement issuance refused' USING ERRCODE = '23514';
    END IF;
    SELECT p.* INTO policy FROM @ledger@.product_versions p
        WHERE p.product_id = p_product AND p.product_version = p_version::numeric;
    IF NOT FOUND OR policy.scope <> 'account' OR policy.profile NOT IN ('A','C','D') THEN
        RAISE EXCEPTION 'entitlement issuance refused' USING ERRCODE = '23514';
    END IF;

    -- ADR 0048 source tuple. Subtract 2^64 for upper-half unsigned values
    -- to preserve their wire bytes through PostgreSQL's signed send functions.
    request := convert_to('oteryn.entitlement.source', 'UTF8') || decode('000103', 'hex')
        || uuid_send(p_source)
        || int4send((CASE WHEN p_ordinal > 2147483647 THEN p_ordinal - 4294967296
                         ELSE p_ordinal END)::integer)
        || int4send(octet_length(convert_to(p_product, 'UTF8'))) || convert_to(p_product, 'UTF8')
        || int8send((CASE WHEN policy.product_version > 9223372036854775807
                         THEN policy.product_version - 18446744073709551616
                         ELSE policy.product_version END)::bigint)
        || uuid_send(policy.artifact_id)
        || int8send((CASE WHEN policy.artifact_revision > 9223372036854775807
                         THEN policy.artifact_revision - 18446744073709551616
                         ELSE policy.artifact_revision END)::bigint)
        || policy.artifact_digest || decode('0001', 'hex') || uuid_send(p_account)
        || decode('00', 'hex') || int8send(1) || int8send(p_seconds)
        || CASE WHEN p_starts IS NULL THEN decode('00', 'hex')
                ELSE decode('01', 'hex') || int8send(p_starts) END;
    digest := sha256(request);

    -- The two-int lock space separates operation locks from the fixture's
    -- single-bigint source locks. Acquire operation before source on every call.
    PERFORM pg_advisory_xact_lock(1467, hashtext(p_operation::text));
    PERFORM pg_advisory_xact_lock(('x' || left(replace(p_source::text, '-', ''), 16))::bit(64)::bigint);

    SELECT e.* INTO prior FROM @ledger@.events e
        JOIN @ledger@.rights r ON r.entitlement_id = e.entitlement_id
        WHERE e.operation_id = p_operation AND r.account_id = p_account;
    IF FOUND THEN
        IF prior.request_bytes = request AND prior.request_digest = digest
            AND EXISTS (SELECT FROM @ledger@.source_events s
                WHERE s.entitlement_id = prior.entitlement_id AND s.revision = prior.revision
                  AND s.source_kind = 'admin_grant' AND s.source_record_id = p_source
                  AND s.source_unit = p_ordinal)
        THEN
            RETURN QUERY SELECT prior.entitlement_id, prior.revision,
                prior.effective_from::timestamptz, prior.effective_until::timestamptz;
            RETURN;
        END IF;
        RAISE EXCEPTION 'entitlement issuance conflicts with recorded request' USING ERRCODE = '23505';
    END IF;
    IF EXISTS (SELECT FROM @ledger@.events e WHERE e.operation_id = p_operation)
        OR EXISTS (SELECT FROM @ledger@.source_events s WHERE s.source_kind = 'admin_grant'
            AND s.source_record_id = p_source AND s.source_unit = p_ordinal)
    THEN
        RAISE EXCEPTION 'entitlement issuance conflicts with recorded request' USING ERRCODE = '23505';
    END IF;

    IF account_status <> 'active' OR EXISTS (SELECT FROM @platform@.account_terminations t
        WHERE t.account_id = p_account AND t.cancelled_at IS NULL AND t.finalized_at IS NULL)
    THEN
        RAISE EXCEPTION 'entitlement issuance refused' USING ERRCODE = '23514';
    END IF;
    PERFORM FROM @ledger@.activation a
        WHERE a.product_id = p_product AND a.product_version = policy.product_version FOR SHARE;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'entitlement issuance refused' USING ERRCODE = '23514';
    END IF;

    decision := clock_timestamp();
    now_second := extract(epoch FROM date_trunc('second', decision))::bigint;
    start_second := coalesce(p_starts, now_second);
    IF start_second < now_second OR start_second > now_second + 604800 - p_seconds THEN
        RAISE EXCEPTION 'invalid entitlement issuance interval' USING ERRCODE = '22023';
    END IF;
    INSERT INTO @ledger@.rights AS r
        (product_id, product_version, profile, scope, allow_open_end, account_id)
        VALUES (p_product, policy.product_version, policy.profile, policy.scope,
            policy.allow_open_end, p_account)
        RETURNING r.entitlement_id INTO right_id;
    INSERT INTO @ledger@.events
        (entitlement_id, revision, operation_id, request_bytes, request_digest, event_kind,
         state, effective_from, effective_until, cause_kind, cause_id, decision_at)
        VALUES (right_id, 1, p_operation, request, digest, 'grant_active',
            'active', to_timestamp(start_second), to_timestamp(start_second + p_seconds),
            'admin_grant', p_source, decision);
    INSERT INTO @ledger@.source_events
        (source_kind, source_record_id, source_unit, entitlement_id, revision, product_id, product_version)
        VALUES ('admin_grant', p_source, p_ordinal, right_id, 1, p_product, policy.product_version);
    -- Flush these deferred invoker triggers while the definer still has table access.
    SET CONSTRAINTS @ledger@.check_event_links, @ledger@.check_source_links IMMEDIATE;
    SET CONSTRAINTS @ledger@.check_event_links, @ledger@.check_source_links DEFERRED;
    RETURN QUERY SELECT right_id, 1::bigint, to_timestamp(start_second),
        to_timestamp(start_second + p_seconds);
END;
$function$;
$ddl$, '@ledger@', pg_catalog.quote_ident(ledger_schema)),
       '@platform@', pg_catalog.quote_ident(platform_schema));

    signature := pg_catalog.format(
        '%I.issue_admin_account_grant(uuid, uuid, bigint, uuid, text, text, integer, bigint)', ledger_schema);
    EXECUTE 'REVOKE ALL ON FUNCTION ' || signature || ' FROM PUBLIC';
    IF EXISTS (SELECT FROM pg_catalog.pg_roles WHERE rolname = 'oteryn_entitlement_issuer' AND NOT rolcanlogin) THEN
        EXECUTE pg_catalog.format('GRANT USAGE ON SCHEMA %I TO oteryn_entitlement_issuer', ledger_schema);
        EXECUTE 'GRANT EXECUTE ON FUNCTION ' || signature || ' TO oteryn_entitlement_issuer';
    END IF;
END;
$migration$;
