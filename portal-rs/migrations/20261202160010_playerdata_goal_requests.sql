CREATE TABLE pd_journal_goal_requests (
    account_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    id uuid NOT NULL,
    request_digest bytea NOT NULL,
    PRIMARY KEY (account_id, id)
);

CREATE FUNCTION pd_journal_goal_digest(kind text, title text, remind_on date)
RETURNS bytea LANGUAGE sql AS $$
    SELECT sha256(convert_to(jsonb_build_array(kind, title, remind_on - DATE '2000-01-01')::text, 'UTF8'))
$$;

CREATE FUNCTION pd_record_journal_goal_request() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO pd_journal_goal_requests(account_id,id,request_digest)
        VALUES (NEW.account_id,NEW.id,pd_journal_goal_digest(NEW.kind,NEW.title,NEW.remind_on));
    RETURN NEW;
END;
$$;

CREATE TRIGGER pd_created_journal_goal_request AFTER INSERT ON pd_journal_goals
    FOR EACH ROW EXECUTE FUNCTION pd_record_journal_goal_request();

INSERT INTO pd_journal_goal_requests(account_id,id,request_digest)
    SELECT account_id,id,pd_journal_goal_digest(kind,title,remind_on) FROM pd_journal_goals;

CREATE FUNCTION pd_remove_closed_account_goal_requests() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM pd_journal_goal_requests WHERE account_id = NEW.id;
    RETURN NEW;
END;
$$;

CREATE TRIGGER pd_closed_account_goal_requests AFTER UPDATE OF status ON accounts
    FOR EACH ROW WHEN (OLD.status IS DISTINCT FROM NEW.status AND NEW.status = 'closed')
    EXECUTE FUNCTION pd_remove_closed_account_goal_requests();
