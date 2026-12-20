-- Keep the same pending refund binding available to both worker versions.
-- The portal migrator commits this together with the rename on upgrades
-- from before 20261205043000.
ALTER TABLE stripe_reconciliation_pending_refunds ADD COLUMN charge_id text;

UPDATE stripe_reconciliation_pending_refunds SET charge_id = capture_id;

ALTER TABLE stripe_reconciliation_pending_refunds
    ALTER COLUMN charge_id SET NOT NULL,
    ADD CONSTRAINT stripe_pending_refund_capture_matches_charge CHECK (capture_id = charge_id);

CREATE FUNCTION stripe_pending_refund_fill_binding() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    NEW.charge_id := COALESCE(NEW.charge_id, NEW.capture_id);
    NEW.capture_id := COALESCE(NEW.capture_id, NEW.charge_id);
    RETURN NEW;
END;
$$;

CREATE TRIGGER stripe_pending_refund_fill_binding
BEFORE INSERT ON stripe_reconciliation_pending_refunds
FOR EACH ROW EXECUTE FUNCTION stripe_pending_refund_fill_binding();
