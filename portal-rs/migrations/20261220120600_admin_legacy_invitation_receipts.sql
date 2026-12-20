-- Keep only the issuer's submission outcome when an invitation is removed.
DELETE FROM staff_create_receipts r USING account_terminations t
WHERE r.operation = 'staff_invitation' AND r.actor = t.account_id AND t.disposed_at IS NOT NULL;

UPDATE staff_create_receipts r
SET result_id = '00000000-0000-0000-0000-000000000000', input_sha256 = decode(repeat('00', 32), 'hex')
WHERE r.operation = 'staff_invitation' AND r.result_id <> '00000000-0000-0000-0000-000000000000'
  AND NOT EXISTS (SELECT FROM staff_invitations i WHERE i.id = r.result_id);

CREATE FUNCTION staff_invitation_clear_create_receipt() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    UPDATE staff_create_receipts
    SET result_id = '00000000-0000-0000-0000-000000000000', input_sha256 = decode(repeat('00', 32), 'hex')
    WHERE operation = 'staff_invitation' AND actor = OLD.inviter AND result_id = OLD.id;
    RETURN NULL;
END;
$$;

CREATE TRIGGER staff_invitation_clear_create_receipt
AFTER DELETE ON staff_invitations FOR EACH ROW
EXECUTE FUNCTION staff_invitation_clear_create_receipt();

CREATE FUNCTION staff_invitation_forget_disposed_issuer_receipts() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM staff_create_receipts WHERE operation = 'staff_invitation' AND actor = NEW.account_id;
    RETURN NULL;
END;
$$;

CREATE TRIGGER staff_invitation_forget_disposed_issuer_receipts
AFTER UPDATE OF disposed_at ON account_terminations
FOR EACH ROW WHEN (OLD.disposed_at IS NULL AND NEW.disposed_at IS NOT NULL)
EXECUTE FUNCTION staff_invitation_forget_disposed_issuer_receipts();
