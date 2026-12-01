-- A constant initial revision avoids rewriting existing note tables. Tokens
-- also bind the account, the subject and whether a body exists.
ALTER TABLE pd_weekly_notes ADD COLUMN edit_revision uuid NOT NULL DEFAULT '00000000-0000-0000-0000-000000000000';
ALTER TABLE pd_report_notes ADD COLUMN edit_revision uuid NOT NULL DEFAULT '00000000-0000-0000-0000-000000000000';
ALTER TABLE pd_weekly_notes ALTER COLUMN edit_revision SET DEFAULT gen_random_uuid();
ALTER TABLE pd_report_notes ALTER COLUMN edit_revision SET DEFAULT gen_random_uuid();

-- A clear physically removes the body. Rotate the account's version for blank
-- editors so an editor opened before a save/clear cycle cannot recreate a note.
CREATE TABLE pd_note_clear_revisions (
    account_id uuid PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
    revision uuid NOT NULL
);

CREATE TABLE pd_journal_goal_deletions (
    account_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    id uuid NOT NULL,
    create_digest bytea NOT NULL CHECK (octet_length(create_digest) = 32),
    PRIMARY KEY (account_id, id)
);

CREATE FUNCTION pd_journal_goal_digest(kind text, title text, remind_on date)
RETURNS bytea LANGUAGE sql STABLE AS $$
    SELECT sha256(convert_to(jsonb_build_array(kind, title, remind_on - DATE '2000-01-01')::text, 'UTF8'));
$$;

-- Capture the create fields even when the goal predates this migration.
CREATE FUNCTION pd_record_journal_goal_deletion() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM accounts WHERE id = OLD.account_id AND status <> 'closed') THEN
        INSERT INTO pd_journal_goal_deletions(account_id, id, create_digest)
        VALUES (OLD.account_id, OLD.id, pd_journal_goal_digest(OLD.kind, OLD.title, OLD.remind_on));
    END IF;
    RETURN OLD;
END;
$$;

CREATE TRIGGER pd_journal_goal_deleted AFTER DELETE ON pd_journal_goals
    FOR EACH ROW EXECUTE FUNCTION pd_record_journal_goal_deletion();

-- Protect the deletion decision during a rolling application rollback too.
CREATE FUNCTION pd_refuse_deleted_journal_goal() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM pd_journal_goal_deletions WHERE account_id = NEW.account_id AND id = NEW.id) THEN
        RETURN NULL;
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER pd_journal_goal_before_create BEFORE INSERT ON pd_journal_goals
    FOR EACH ROW EXECUTE FUNCTION pd_refuse_deleted_journal_goal();

CREATE FUNCTION pd_remove_closed_account_edit_metadata() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM pd_journal_goal_deletions WHERE account_id = NEW.id;
    DELETE FROM pd_note_clear_revisions WHERE account_id = NEW.id;
    RETURN NEW;
END;
$$;

CREATE TRIGGER pd_closed_account_edit_metadata AFTER UPDATE OF status ON accounts
    FOR EACH ROW WHEN (OLD.status IS DISTINCT FROM NEW.status AND NEW.status = 'closed')
    EXECUTE FUNCTION pd_remove_closed_account_edit_metadata();
