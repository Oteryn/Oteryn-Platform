-- Keep issuer-scoped replay evidence independent of the invitation and its
-- delivery payload. The key has no recipient, invitation ID or token.
CREATE TABLE staff_invite_requests (
    invited_by uuid NOT NULL,
    request_key uuid NOT NULL,
    PRIMARY KEY (invited_by, request_key)
);

CREATE FUNCTION staff_invite_forget_disposed_issuer_requests() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM staff_invite_requests WHERE invited_by = NEW.account_id;
    RETURN NULL;
END;
$$;

CREATE TRIGGER staff_invite_forget_disposed_issuer_requests
AFTER UPDATE OF disposed_at ON account_terminations
FOR EACH ROW WHEN (OLD.disposed_at IS NULL AND NEW.disposed_at IS NOT NULL)
EXECUTE FUNCTION staff_invite_forget_disposed_issuer_requests();

CREATE FUNCTION staff_invite_reserve_request() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO staff_invite_requests (invited_by, request_key)
    VALUES (NEW.invited_by, NEW.request_key);
    RETURN NULL;
END;
$$;

-- Install the trigger before copying existing keys so issuance cannot leave a
-- gap. The same uniqueness fence also covers writers on the previous version.
CREATE TRIGGER staff_invite_reserve_request
AFTER INSERT ON staff_invites
FOR EACH ROW WHEN (NEW.request_key IS NOT NULL)
EXECUTE FUNCTION staff_invite_reserve_request();

INSERT INTO staff_invite_requests (invited_by, request_key)
SELECT i.invited_by, i.request_key
FROM staff_invites i
WHERE i.request_key IS NOT NULL AND NOT EXISTS (
    SELECT FROM account_terminations t WHERE t.account_id = i.invited_by
        AND t.disposed_at IS NOT NULL
);

ALTER TABLE staff_invite_requests
    ADD FOREIGN KEY (invited_by) REFERENCES accounts(id) ON DELETE CASCADE;
