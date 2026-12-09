-- ENT-2. The runtime needs namespace lookup and SELECT on the four views.
-- Down-step (use the derived ledger schema for isolated Platform schemas):
-- REVOKE SELECT ON entitlement.account_history, entitlement.historical_character_issuance,
--     entitlement.account_reservation_history, entitlement.current_rights FROM oteryn_portal;
-- REVOKE USAGE ON SCHEMA entitlement FROM oteryn_portal;
DO $migration$
DECLARE
    platform_schema text := current_schema();
    ledger_schema text := CASE WHEN platform_schema = 'public' THEN 'entitlement'
        ELSE 'entitlement_' || md5(platform_schema) END;
BEGIN
    -- Local and CI databases can run the migrations without a separate runtime role.
    IF EXISTS (SELECT FROM pg_catalog.pg_roles WHERE rolname = 'oteryn_portal') THEN
        EXECUTE format('GRANT USAGE ON SCHEMA %I TO oteryn_portal', ledger_schema);
        EXECUTE format('GRANT SELECT ON %1$I.account_history, %1$I.historical_character_issuance,
            %1$I.account_reservation_history, %1$I.current_rights TO oteryn_portal', ledger_schema);
    END IF;
END;
$migration$;
