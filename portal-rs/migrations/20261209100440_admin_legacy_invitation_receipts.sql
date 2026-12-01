-- A successful submission stays recorded when the recipient's invitation
-- is erased. Existing invitations have no submission key to copy.
CREATE TABLE staff_invitation_receipts (
    inviter uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    request_key uuid NOT NULL,
    invitation_id uuid UNIQUE REFERENCES staff_invitations(id) ON DELETE SET NULL,
    PRIMARY KEY (inviter, request_key)
);

CREATE FUNCTION staff_invitation_forget_disposed_issuer_receipts() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM staff_invitation_receipts WHERE inviter = NEW.account_id;
    RETURN NULL;
END;
$$;

CREATE TRIGGER staff_invitation_forget_disposed_issuer_receipts
AFTER UPDATE OF disposed_at ON account_terminations
FOR EACH ROW WHEN (OLD.disposed_at IS NULL AND NEW.disposed_at IS NOT NULL)
EXECUTE FUNCTION staff_invitation_forget_disposed_issuer_receipts();
