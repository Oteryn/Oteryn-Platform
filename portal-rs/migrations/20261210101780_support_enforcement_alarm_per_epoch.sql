-- A3 and the alarm worker take this lock before the command row. Also drain
-- command publishers, which do not need the restore lock.
SELECT id FROM character_restore_locks WHERE id = 1 FOR UPDATE;
LOCK TABLE support_enforcement_commands IN SHARE ROW EXCLUSIVE MODE;

-- Zero identifies the original receipt sequence, independent of the Game
-- recovery generation in its receipts. A reopen uses its new generation.
CREATE TABLE support_enforcement_alarm_candidates (
    operation_id uuid NOT NULL REFERENCES support_enforcement_commands(operation_id),
    result_epoch bigint NOT NULL CHECK (result_epoch >= 0),
    published_at timestamptz NOT NULL,
    PRIMARY KEY (operation_id, result_epoch)
);
CREATE INDEX support_enforcement_alarm_due
    ON support_enforcement_alarm_candidates (published_at, operation_id, result_epoch);

-- Reconstruct each deadline from the durable inputs. A closed epoch without a
-- receipt breached only if it was still open when the deadline passed.
WITH openings AS (
    SELECT operation_id, 0::bigint AS result_epoch, created_at AS opened_at
    FROM support_enforcement_commands
    UNION ALL
    SELECT reopen.operation_id, reopen.new_generation, notice.received_at
    FROM support_enforcement_reopens reopen
    JOIN support_enforcement_restore_events event USING (new_generation)
    JOIN character_restore_notices notice USING (restore_event_id)
), epochs AS (
    SELECT *,
           lead(opened_at) OVER (PARTITION BY operation_id ORDER BY result_epoch) AS closed_at
    FROM openings
), first_receipts AS (
    SELECT operation_id, 0::bigint AS result_epoch, min(received_at) AS received_at
    FROM support_enforcement_results GROUP BY operation_id
    UNION ALL
    SELECT operation_id, result_epoch, min(received_at) AS received_at
    FROM support_enforcement_replacement_results GROUP BY operation_id, result_epoch
), alarms AS (
    -- Pre-epoch alarms were raised for the active sequence. The worker
    -- assigned the audit UUID after taking the restore lock, whereas its
    -- supplied created_at could have been sampled before taking that lock.
    SELECT target, after->'result_epoch' AS result_epoch,
           greatest(created_at, uuid_extract_timestamp(id)) AS raised_at
    FROM audit_log
    WHERE action = 'support.enforcement_result_overdue' AND actor IS NULL
)
INSERT INTO support_enforcement_alarm_candidates (operation_id, result_epoch, published_at)
SELECT epoch.operation_id, epoch.result_epoch, command.created_at
FROM epochs epoch
JOIN support_enforcement_commands command USING (operation_id)
LEFT JOIN first_receipts receipt USING (operation_id, result_epoch)
WHERE (receipt.received_at > command.created_at + interval '5 minutes'
       OR (receipt.received_at IS NULL
           AND (epoch.closed_at IS NULL OR epoch.closed_at > command.created_at + interval '5 minutes')))
  AND NOT EXISTS (
      SELECT 1 FROM alarms alarm
      WHERE alarm.target = epoch.operation_id::text
        AND (alarm.result_epoch = to_jsonb(epoch.result_epoch)
             OR (alarm.result_epoch IS NULL
                 AND alarm.raised_at >= epoch.opened_at
                 AND (epoch.closed_at IS NULL OR alarm.raised_at < epoch.closed_at)))
  );

CREATE OR REPLACE FUNCTION support_enforcement_track_command() RETURNS trigger LANGUAGE plpgsql AS $$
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

    INSERT INTO support_enforcement_alarm_candidates (operation_id, result_epoch, published_at)
    VALUES (NEW.operation_id, 0, NEW.created_at);
    RETURN NEW;
END $$;

CREATE OR REPLACE FUNCTION support_enforcement_track_reopen() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM support_enforcement_alarm_candidates candidate
    USING support_enforcement_restore_events event
    JOIN character_restore_notices notice USING (restore_event_id)
    WHERE event.new_generation = NEW.new_generation
      AND candidate.operation_id = NEW.operation_id
      AND candidate.result_epoch < NEW.new_generation
      AND notice.received_at <= candidate.published_at + interval '5 minutes';

    INSERT INTO support_enforcement_alarm_candidates (operation_id, result_epoch, published_at)
    SELECT operation_id, NEW.new_generation, created_at FROM support_enforcement_commands
    WHERE operation_id = NEW.operation_id;
    RETURN NEW;
END $$;

CREATE OR REPLACE FUNCTION support_enforcement_track_result() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM support_enforcement_alarm_candidates
    WHERE operation_id = NEW.operation_id
      AND result_epoch = 0
      AND NEW.received_at <= published_at + interval '5 minutes';
    RETURN NEW;
END $$;

CREATE OR REPLACE FUNCTION support_enforcement_track_replacement_result() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM support_enforcement_alarm_candidates
    WHERE operation_id = NEW.operation_id
      AND result_epoch = NEW.result_epoch
      AND NEW.received_at <= published_at + interval '5 minutes';
    RETURN NEW;
END $$;

-- Older workers may still be running during an upgrade. Empty their queues
-- after rebuilding pending work so they cannot issue duplicate alarms.
DELETE FROM support_enforcement_result_candidates;
DELETE FROM support_enforcement_recovered_alarm_candidates;
