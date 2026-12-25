ALTER TABLE tickets
    ADD COLUMN priority text NOT NULL DEFAULT 'normal' CHECK (priority IN ('low','normal','high','urgent')),
    ADD COLUMN staff_wait_since timestamptz;

UPDATE tickets t SET staff_wait_since=COALESCE(
    (SELECT min(m.created_at) FROM ticket_messages m WHERE m.ticket_id=t.id AND m.author_kind='user'
        AND m.id > COALESCE((SELECT max_id.id FROM ticket_messages max_id WHERE max_id.ticket_id=t.id AND max_id.author_kind='staff' AND NOT max_id.internal ORDER BY id DESC LIMIT 1),'00000000-0000-0000-0000-000000000000'::uuid)),
    t.last_message_at) WHERE status IN ('open','waiting_staff');

CREATE FUNCTION ticket_staff_wait_clock() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.status NOT IN ('open','waiting_staff') THEN
        NEW.staff_wait_since := NULL;
    ELSIF TG_OP='INSERT' THEN
        NEW.staff_wait_since := NEW.created_at;
    ELSIF OLD.staff_wait_since IS NULL THEN
        NEW.staff_wait_since := statement_timestamp();
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER ticket_staff_wait BEFORE INSERT OR UPDATE OF status ON tickets
    FOR EACH ROW EXECUTE FUNCTION ticket_staff_wait_clock();

CREATE INDEX tickets_staff_triage ON tickets
    ((CASE priority WHEN 'urgent' THEN 0 WHEN 'high' THEN 1 WHEN 'normal' THEN 2 ELSE 3 END),
     staff_wait_since, created_at, id);
