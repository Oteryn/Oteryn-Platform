-- A completed disposal must detach surviving approvals in the same transaction.
CREATE FUNCTION platform_detach_disposed_staff_invite_approver() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    -- Disposal already owns the account and closure locks. Let the worker
    -- retry the whole transaction if a surviving invite is locked elsewhere.
    WITH approvals AS (
        SELECT id FROM staff_invites
        WHERE approved_by = NEW.account_id
        ORDER BY id FOR NO KEY UPDATE NOWAIT
    )
    UPDATE staff_invites i SET approved_by = NULL
    FROM approvals WHERE i.id = approvals.id;
    RETURN NEW;
END;
$$;

-- Drain in-flight disposal before installing the trigger and repairing older
-- rows. Dispose callers take a row lock on this table before touching invites.
LOCK TABLE account_terminations IN EXCLUSIVE MODE;

CREATE TRIGGER platform_detach_disposed_staff_invite_approver
    BEFORE UPDATE OF disposed_at ON account_terminations
    FOR EACH ROW
    WHEN (OLD.disposed_at IS NULL AND NEW.disposed_at IS NOT NULL)
    EXECUTE FUNCTION platform_detach_disposed_staff_invite_approver();

UPDATE staff_invites i SET approved_by = NULL
WHERE EXISTS (
    SELECT 1 FROM account_terminations t
    WHERE t.account_id = i.approved_by AND t.disposed_at IS NOT NULL
);
