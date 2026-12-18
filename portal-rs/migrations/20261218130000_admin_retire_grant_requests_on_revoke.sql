-- A pending privileged grant or revocation request describes the membership it
-- was made against. Once that membership is removed by any path, the request
-- is retired so a later approval cannot act on stale state.
-- Serialize the backfill and trigger installation with the RBAC writers.
SELECT pg_advisory_xact_lock(71010);

-- Retire grant requests whose target lost the role after the request was made.
-- Audit IDs are time-ordered and appended under the RBAC writer lock.
UPDATE privileged_role_grants AS pending
SET expires_at = clock_timestamp()
WHERE pending.approved_by IS NULL
  AND pending.declined_by IS NULL
  AND pending.operator_approved_at IS NULL
  AND NOT pending.revocation
  AND pending.expires_at > clock_timestamp()
  AND EXISTS (
      SELECT 1
      FROM audit_log AS requested
      JOIN audit_log AS revoked
        ON revoked.id > requested.id
       AND revoked.action = 'rbac.role.revoked'
       AND revoked.target = requested.target
       AND revoked.before ->> 'role' = pending.role::text
      WHERE requested.request_id = pending.id
        AND requested.action = 'rbac.role.grant_requested'
        AND requested.target = pending.target::text
  );

CREATE FUNCTION retire_privileged_role_requests_on_revoke() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    UPDATE privileged_role_grants
    SET expires_at = clock_timestamp()
    WHERE target = OLD.account_id AND role = OLD.role_id
      AND approved_by IS NULL AND declined_by IS NULL
      AND operator_approved_at IS NULL
      AND expires_at > clock_timestamp();
    RETURN NULL;
END;
$$;

CREATE TRIGGER retire_privileged_role_requests_on_revoke
AFTER DELETE ON account_roles
FOR EACH ROW EXECUTE FUNCTION retire_privileged_role_requests_on_revoke();
