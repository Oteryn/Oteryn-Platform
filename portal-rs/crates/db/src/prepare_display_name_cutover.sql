-- Writers that already hold an account lock must finish before the snapshot.
LOCK TABLE accounts IN ACCESS EXCLUSIVE MODE;

CREATE TABLE account_display_name_reconciliation (
    account_id uuid PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
    account_name text NOT NULL,
    profile_name text NOT NULL,
    choice text CHECK (choice IN ('account', 'profile'))
);

CREATE FUNCTION freeze_legacy_display_names() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.status = 'closed' THEN
        NEW.display_name := '';
        NEW.profile_display_name := '';
        DELETE FROM account_display_name_reconciliation WHERE account_id = NEW.id;
        RETURN NEW;
    END IF;
    IF TG_OP = 'INSERT' AND NEW.display_name = '' AND NEW.profile_display_name = '' THEN
        RETURN NEW;
    END IF;
    RAISE EXCEPTION 'display-name reconciliation is in progress' USING ERRCODE = '55000';
END;
$$;
CREATE TRIGGER freeze_legacy_display_names
    BEFORE INSERT OR UPDATE OF display_name, profile_display_name ON accounts
    FOR EACH ROW EXECUTE FUNCTION freeze_legacy_display_names();
CREATE TRIGGER redact_frozen_display_names
    BEFORE UPDATE OF status ON accounts
    FOR EACH ROW WHEN (NEW.status = 'closed' AND OLD.status IS DISTINCT FROM NEW.status)
    EXECUTE FUNCTION freeze_legacy_display_names();

UPDATE accounts SET display_name = '', profile_display_name = ''
WHERE status = 'closed' AND (display_name <> '' OR profile_display_name <> '');

-- The legacy columns started empty. A populated profile value or a recorded
-- owner clear is evidence of an owner edit. A competing staff edit makes the
-- ordering ambiguous: transaction start time does not order account locks.
WITH edits AS (
    SELECT target,
           bool_or(action = 'account.profile.updated') AS owner_edited,
           bool_or(action = 'account.profile.updated' AND after->'has_display_name' = 'false')
               AS owner_cleared,
           bool_or(action = 'players.account.edited') AS staff_edited
    FROM audit_log
    WHERE (action = 'account.profile.updated' AND target = actor::text)
       OR (action = 'players.account.edited' AND after->>'field' = 'display-name')
    GROUP BY target
)
INSERT INTO account_display_name_reconciliation (account_id, account_name, profile_name, choice)
SELECT a.id, a.display_name, a.profile_display_name,
       CASE WHEN e.staff_edited THEN NULL
            WHEN a.profile_display_name <> '' OR e.owner_cleared THEN 'profile'
       END
FROM accounts a LEFT JOIN edits e ON e.target = a.id::text
WHERE a.status <> 'closed'
  AND a.display_name <> a.profile_display_name
  AND (a.profile_display_name <> '' OR e.owner_edited);
