-- Keep the backfill and trigger installation atomic with publication and A3.
-- A3 locks its command before writing a result. Drain those writers first.
LOCK TABLE support_enforcement_commands IN EXCLUSIVE MODE;
LOCK TABLE support_enforcement_results IN SHARE ROW EXCLUSIVE MODE;

CREATE TABLE support_enforcement_expiry_candidates (
    sanction_stream_id uuid PRIMARY KEY,
    position bigint NOT NULL UNIQUE REFERENCES support_enforcement_commands(position),
    profile text NOT NULL,
    expires_at_ms bigint NOT NULL
);
CREATE INDEX support_enforcement_expiry_due
    ON support_enforcement_expiry_candidates (profile, expires_at_ms, position);

-- One pending alarm per published operation. Either the first receipt or the
-- transaction that raises the alarm retires this row permanently.
CREATE TABLE support_enforcement_result_candidates (
    operation_id uuid PRIMARY KEY REFERENCES support_enforcement_commands(operation_id),
    published_at timestamptz NOT NULL
);
CREATE INDEX support_enforcement_result_due
    ON support_enforcement_result_candidates (published_at, operation_id);

INSERT INTO support_enforcement_expiry_candidates
SELECT sanction_stream_id, position, profile,
       (convert_from(command, 'UTF8')::jsonb->>'expires_at_ms')::bigint
FROM (
    SELECT DISTINCT ON (sanction_stream_id) *
    FROM support_enforcement_commands
    ORDER BY sanction_stream_id, decision_revision DESC, position DESC
) AS latest
WHERE intent IN ('APPLY', 'REPLACE');

INSERT INTO support_enforcement_result_candidates
SELECT c.operation_id, c.created_at FROM support_enforcement_commands c
WHERE NOT EXISTS (
    SELECT 1 FROM support_enforcement_results r WHERE r.operation_id = c.operation_id
);

CREATE FUNCTION support_enforcement_track_command() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.intent IN ('APPLY', 'REPLACE') THEN
        INSERT INTO support_enforcement_expiry_candidates
        VALUES (NEW.sanction_stream_id, NEW.position, NEW.profile,
                (convert_from(NEW.command, 'UTF8')::jsonb->>'expires_at_ms')::bigint)
        ON CONFLICT (sanction_stream_id) DO UPDATE
            SET position = excluded.position, expires_at_ms = excluded.expires_at_ms;
    ELSE
        DELETE FROM support_enforcement_expiry_candidates
        WHERE sanction_stream_id = NEW.sanction_stream_id;
    END IF;

    INSERT INTO support_enforcement_result_candidates VALUES (NEW.operation_id, NEW.created_at);
    RETURN NEW;
END $$;
CREATE TRIGGER support_enforcement_track_command
    AFTER INSERT ON support_enforcement_commands
    FOR EACH ROW EXECUTE FUNCTION support_enforcement_track_command();

CREATE FUNCTION support_enforcement_track_result() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM support_enforcement_result_candidates WHERE operation_id = NEW.operation_id;
    RETURN NEW;
END $$;
CREATE TRIGGER support_enforcement_track_result
    AFTER INSERT ON support_enforcement_results
    FOR EACH ROW EXECUTE FUNCTION support_enforcement_track_result();
