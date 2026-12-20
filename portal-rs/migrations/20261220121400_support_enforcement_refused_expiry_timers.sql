-- Match receipt ingestion's lock order while repairing existing streams.
SELECT id FROM character_restore_locks WHERE id = 1 FOR SHARE;
SELECT singleton FROM support_enforcement_counter WHERE singleton FOR UPDATE;

-- Receipt ingestion already holds the restore and publication locks.
CREATE OR REPLACE FUNCTION support_rearm_enforcement_timer_after_rejection(rejected_operation uuid)
RETURNS void LANGUAGE sql AS $$
    UPDATE support_character_enforcement_decisions d
    SET reconcile_at_ms = d.expires_at_ms,
        expiry_blocked_by = NULL
    FROM support_enforcement_commands rejected
    CROSS JOIN LATERAL (
        SELECT c.operation_id, c.position, r.state
        FROM support_enforcement_commands c
        JOIN support_enforcement_current_results r ON r.operation_id = c.operation_id
        WHERE c.sanction_stream_id = rejected.sanction_stream_id
          AND r.terminal AND r.state IN ('APPLIED', 'REPLACED', 'REVOKED', 'EXPIRED')
        ORDER BY c.decision_revision DESC, c.position DESC
        LIMIT 1
    ) confirmed
    WHERE rejected.operation_id = rejected_operation
      AND confirmed.position < rejected.position AND confirmed.state IN ('APPLIED', 'REPLACED')
      AND d.operation_id = confirmed.operation_id
      AND d.reconcile_at_ms IS NULL AND d.expires_at_ms IS NOT NULL
      AND NOT EXISTS (
          -- An earlier terminal refusal permits rearming for the worker to
          -- record the newer refusal as the block, without issuing another expiry.
          SELECT 1 FROM support_enforcement_commands expiry
          LEFT JOIN support_enforcement_current_results outcome
            ON outcome.operation_id = expiry.operation_id AND outcome.terminal
          WHERE expiry.sanction_stream_id = d.sanction_id
            AND expiry.decision_revision = d.decision_revision
            AND expiry.intent = 'EXPIRE' AND expiry.position > confirmed.position
            AND (expiry.position >= rejected.position OR outcome.state IS DISTINCT FROM 'REJECTED')
      )
      -- Keep a recorded block while it still names the rejected journal head.
      AND (d.expiry_blocked_by IS NULL OR NOT EXISTS (
          SELECT 1
          FROM (
              SELECT c.operation_id FROM support_enforcement_commands c
              WHERE c.sanction_stream_id = d.sanction_id
              ORDER BY c.decision_revision DESC, c.position DESC
              LIMIT 1
          ) head
          JOIN support_enforcement_current_results r ON r.operation_id = head.operation_id
          WHERE head.operation_id = d.expiry_blocked_by AND r.terminal AND r.state = 'REJECTED'
      ));
$$;

-- The latest current restore rejection per stream bounds the backfill.
SELECT support_rearm_enforcement_timer_after_rejection(rejected.operation_id)
FROM (
    SELECT DISTINCT ON (c.sanction_stream_id) c.operation_id
    FROM support_enforcement_replacement_results r
    JOIN support_enforcement_commands c ON c.operation_id = r.operation_id
    WHERE r.terminal AND r.state = 'REJECTED'
      AND r.result_epoch = (
          SELECT max(reopen.new_generation) FROM support_enforcement_reopens reopen
          WHERE reopen.operation_id = r.operation_id
      )
    ORDER BY c.sanction_stream_id, c.position DESC
) rejected;
