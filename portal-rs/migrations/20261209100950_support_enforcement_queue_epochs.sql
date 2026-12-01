-- Keep the upgrade atomic with receipt admission, restore, scan and publication.
SELECT id FROM character_restore_locks WHERE id = 1 FOR UPDATE;
LOCK TABLE support_enforcement_commands IN EXCLUSIVE MODE;

-- Epoch 0 denotes the original receipt sequence. Each reopen uses its positive
-- recovery generation, matching support_enforcement_replacement_results.
ALTER TABLE support_enforcement_result_candidates
    ADD COLUMN result_epoch bigint NOT NULL DEFAULT 0 CHECK (result_epoch >= 0),
    DROP CONSTRAINT support_enforcement_result_candidates_pkey,
    ADD PRIMARY KEY (operation_id, result_epoch);

-- Split only live legacy candidates. Recover distinct breaches from receipt
-- timestamps and restore history. Old alarms lack an epoch. When attribution
-- is ambiguous, carry the live candidate forward as the newest eligible epoch
-- and recover additional epochs only where no legacy alarm could cover them.
WITH epochs AS (
    SELECT operation_id, published_at, 0::bigint AS result_epoch, published_at AS opened_at
    FROM support_enforcement_result_candidates
    UNION ALL
    SELECT pending.operation_id, pending.published_at, reopen.new_generation, notice.received_at
    FROM support_enforcement_result_candidates pending
    JOIN support_enforcement_reopens reopen USING (operation_id)
    JOIN support_enforcement_restore_events event USING (new_generation)
    JOIN character_restore_notices notice USING (restore_event_id)
), windows AS (
    SELECT *, lead(opened_at) OVER (PARTITION BY operation_id ORDER BY result_epoch) AS closed_at
    FROM epochs
), eligible AS (
    SELECT epoch.operation_id, epoch.published_at, epoch.result_epoch, epoch.opened_at,
           max(epoch.result_epoch) OVER (PARTITION BY epoch.operation_id) AS newest_eligible
    FROM windows AS epoch
    LEFT JOIN LATERAL (
        SELECT min(received_at) AS first_at
        FROM (
            SELECT received_at FROM support_enforcement_results
            WHERE epoch.result_epoch = 0 AND operation_id = epoch.operation_id
            UNION ALL
            SELECT received_at FROM support_enforcement_replacement_results
            WHERE operation_id = epoch.operation_id AND result_epoch = epoch.result_epoch
        ) receipts
    ) receipt ON true
    WHERE coalesce(
        receipt.first_at > epoch.published_at + interval '5 minutes',
        epoch.closed_at >= epoch.published_at + interval '5 minutes',
        true
    )
), recovered AS (
    SELECT candidate.operation_id, candidate.published_at, candidate.result_epoch
    FROM eligible candidate
    WHERE candidate.result_epoch = candidate.newest_eligible OR NOT EXISTS (
        SELECT 1 FROM audit_log alarm
        WHERE alarm.action = 'support.enforcement_result_overdue'
          AND alarm.target = candidate.operation_id::text
          AND alarm.created_at >= candidate.opened_at
    )
), retired AS (
    DELETE FROM support_enforcement_result_candidates legacy
    WHERE NOT EXISTS (
        SELECT 1 FROM recovered
        WHERE operation_id = legacy.operation_id AND result_epoch = 0
    )
)
INSERT INTO support_enforcement_result_candidates (operation_id, published_at, result_epoch)
SELECT operation_id, published_at, result_epoch FROM recovered WHERE result_epoch > 0;

CREATE OR REPLACE FUNCTION support_enforcement_track_reopen() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    -- Retire a superseded epoch only if it had yet to breach the publication deadline.
    DELETE FROM support_enforcement_result_candidates
    WHERE operation_id = NEW.operation_id
      AND published_at > clock_timestamp() - interval '5 minutes';

    INSERT INTO support_enforcement_result_candidates (operation_id, published_at, result_epoch)
    SELECT operation_id, created_at, NEW.new_generation FROM support_enforcement_commands
    WHERE operation_id = NEW.operation_id;
    RETURN NEW;
END $$;

CREATE OR REPLACE FUNCTION support_enforcement_track_result() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM support_enforcement_result_candidates
    WHERE operation_id = NEW.operation_id AND result_epoch = 0
      AND NEW.received_at <= published_at + interval '5 minutes';
    RETURN NEW;
END $$;

CREATE OR REPLACE FUNCTION support_enforcement_track_replacement_result() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM support_enforcement_result_candidates
    WHERE operation_id = NEW.operation_id AND result_epoch = NEW.result_epoch
      AND NEW.received_at <= published_at + interval '5 minutes';
    RETURN NEW;
END $$;
