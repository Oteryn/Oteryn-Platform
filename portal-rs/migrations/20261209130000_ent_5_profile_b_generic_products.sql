-- ENT-5. B1 needs positive product enrollment evidence even for accounts with
-- no rights. ENT-2 grants only account projections. Expose the eligible
-- product keys without granting access to policy tables or artifacts.
DO $migration$
DECLARE
    platform_schema text := current_schema();
    ledger_schema text := CASE WHEN platform_schema = 'public' THEN 'entitlement'
        ELSE 'entitlement_' || md5(platform_schema) END;
BEGIN
    EXECUTE format(
        'CREATE VIEW %I.profile_b_generic_products AS
         SELECT DISTINCT product_id, product_version FROM %I.product_versions
         WHERE profile = ''B'' AND scope = ''account''
           AND lease_policy = ''oteryn.profile_b.lease.v1''',
        platform_schema, ledger_schema);
    IF EXISTS (SELECT FROM pg_catalog.pg_roles WHERE rolname = 'oteryn_portal') THEN
        EXECUTE format('GRANT SELECT ON %I.profile_b_generic_products TO oteryn_portal', platform_schema);
    END IF;
END;
$migration$;
