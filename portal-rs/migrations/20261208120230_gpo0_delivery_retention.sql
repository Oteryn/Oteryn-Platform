ALTER TABLE admin_control_deliveries
    ADD COLUMN recorded_at timestamptz,
    ALTER COLUMN signed_request DROP NOT NULL;

-- An older mapping has no independent creation timestamp. Use the delivered
-- event, or the work creation time for replay without a delivered event.
CREATE OR REPLACE FUNCTION admin_control_preserve_dispatch_assignment() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF (to_jsonb(NEW) - ARRAY['outcome','signed_request','recorded_at'])
           IS DISTINCT FROM (to_jsonb(OLD) - ARRAY['outcome','signed_request','recorded_at'])
       OR (OLD.recorded_at IS NOT NULL AND NEW.recorded_at IS DISTINCT FROM OLD.recorded_at)
       OR (NEW.signed_request IS NOT NULL AND NEW.signed_request IS DISTINCT FROM OLD.signed_request)
       OR (OLD.signed_request IS NOT NULL AND NEW.signed_request IS NULL
           AND OLD.recorded_at > clock_timestamp() - interval '720 hours')
       OR (OLD.outcome IS NOT NULL AND NEW.outcome IS DISTINCT FROM OLD.outcome) THEN
        RAISE EXCEPTION 'dispatch assignment and terminal outcome are immutable';
    END IF;
    RETURN NEW;
END;
$$;

UPDATE admin_control_deliveries AS delivery
SET recorded_at = COALESCE(
    (SELECT created_at FROM audit_log WHERE id=delivery.delivered_event_id),
    work.created_at
)
FROM admin_control_requests AS work
WHERE work.request_id=delivery.logical_request_id;

ALTER TABLE admin_control_deliveries
    ALTER COLUMN recorded_at SET NOT NULL,
    ALTER COLUMN recorded_at SET DEFAULT clock_timestamp();

CREATE INDEX admin_control_delivery_payload_retention_idx
    ON admin_control_deliveries (recorded_at) WHERE signed_request IS NOT NULL;

CREATE TRIGGER admin_control_dispatch_identity_retention
    BEFORE DELETE OR TRUNCATE ON admin_control_deliveries
    FOR EACH STATEMENT EXECUTE FUNCTION reject_audit_log_mutation();

ALTER TABLE admin_control_publisher_grants
    ADD COLUMN revoked_at timestamptz CHECK (revoked_at >= issued_at);

CREATE INDEX admin_control_publisher_grant_retention_idx
    ON admin_control_publisher_grants ((least(expires_at,revoked_at)));

CREATE TABLE admin_control_publisher_grant_tombstones (
    environment text NOT NULL,
    dispatch_ref bigint NOT NULL,
    disposition_id uuid NOT NULL,
    body_sha256 text NOT NULL CHECK (body_sha256 ~ '^[A-Za-z0-9_-]{42}[AEIMQUYcgkosw048]$'),
    authority_ended_at timestamptz NOT NULL,
    PRIMARY KEY (environment,dispatch_ref),
    FOREIGN KEY (environment,dispatch_ref) REFERENCES admin_control_deliveries(environment,dispatch_ref)
);

CREATE TRIGGER admin_control_publisher_grant_tombstones_immutable
    BEFORE UPDATE OR DELETE OR TRUNCATE ON admin_control_publisher_grant_tombstones
    FOR EACH STATEMENT EXECUTE FUNCTION reject_audit_log_mutation();
