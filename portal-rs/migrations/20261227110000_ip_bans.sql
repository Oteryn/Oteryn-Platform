-- Platform IP bans and their v2 command wire
-- (OTERYN_V2_IP_BAN_OWNERSHIP_AMENDMENT_2026-11-29, sections 1 and 3).
-- The v1 enforcement journal keeps its own tables, positions and bytes.

-- One transactional counter serializes decisions, publication and results. The
-- epoch names this journal inside every cursor; raise it only when the journal
-- itself is replaced or rewound.
CREATE TABLE ip_ban_counter (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    stream_epoch bigint NOT NULL DEFAULT 1 CHECK (stream_epoch > 0),
    position bigint NOT NULL DEFAULT 0 CHECK (position >= 0)
);
INSERT INTO ip_ban_counter DEFAULT VALUES;

-- The private policy: the current terms of each lineage. The address, the note
-- and the deciding account never leave this table except inside the private
-- command (address only).
CREATE TABLE ip_bans (
    sanction_stream_id uuid PRIMARY KEY CHECK (uuid_extract_version(sanction_stream_id) = 7),
    source_address text NOT NULL
        CHECK (octet_length(source_address) BETWEEN 2 AND 39 AND source_address ~ '^[0-9a-f.:]+$'),
    state text NOT NULL CHECK (state IN ('ACTIVE','REVOKED','EXPIRED')),
    decision_revision bigint NOT NULL CHECK (decision_revision > 0),
    policy_revision bigint NOT NULL CHECK (policy_revision > 0),
    effective_at_ms bigint NOT NULL CHECK (effective_at_ms > 0),
    expires_at_ms bigint NOT NULL CHECK (expires_at_ms > effective_at_ms),
    reason_code integer NOT NULL CHECK (reason_code BETWEEN 1 AND 65535),
    note text NOT NULL CHECK (char_length(note) BETWEEN 1 AND 500),
    decided_by uuid NOT NULL REFERENCES accounts(id),
    decided_at_ms bigint NOT NULL CHECK (decided_at_ms > 0),
    audit_ref uuid NOT NULL CHECK (uuid_extract_version(audit_ref) = 7)
);
CREATE UNIQUE INDEX ip_bans_active_address ON ip_bans(source_address) WHERE state = 'ACTIVE';
CREATE INDEX ip_bans_due ON ip_bans(expires_at_ms) WHERE state = 'ACTIVE';
CREATE INDEX ip_bans_decided_by ON ip_bans(decided_by);

CREATE FUNCTION ip_ban_address_immutable() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' OR NEW.sanction_stream_id <> OLD.sanction_stream_id
       OR NEW.source_address <> OLD.source_address THEN
        RAISE EXCEPTION 'an IP ban lineage keeps its address' USING ERRCODE = '23514';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER ip_bans_address_immutable BEFORE UPDATE OR DELETE ON ip_bans
    FOR EACH ROW EXECUTE FUNCTION ip_ban_address_immutable();

CREATE TABLE ip_ban_commands (
    position bigint PRIMARY KEY CHECK (position > 0),
    operation_id uuid NOT NULL UNIQUE CHECK (uuid_extract_version(operation_id) = 7),
    sanction_stream_id uuid NOT NULL REFERENCES ip_bans(sanction_stream_id),
    decision_revision bigint NOT NULL CHECK (decision_revision > 0),
    intent text NOT NULL CHECK (intent IN ('APPLY','REPLACE','REVOKE','EXPIRE')),
    -- Exact canonical bytes served by A1 and A2, and their SHA-256.
    command bytea NOT NULL CHECK (octet_length(command) BETWEEN 2 AND 1024),
    command_digest text NOT NULL CHECK (command_digest ~ '^[0-9a-f]{64}$'),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp()
);
CREATE INDEX ip_ban_commands_stream ON ip_ban_commands(sanction_stream_id, position DESC);

-- Results under (operation, recovery generation, receipt revision). A restore of
-- the game supersedes the generations it lost; their rows stay as history.
CREATE TABLE ip_ban_results (
    operation_id uuid NOT NULL REFERENCES ip_ban_commands(operation_id),
    recovery_generation bigint NOT NULL CHECK (recovery_generation > 0),
    receipt_revision integer NOT NULL CHECK (receipt_revision BETWEEN 1 AND 65535),
    state text NOT NULL CHECK (state IN
        ('ACCEPTED_PENDING','APPLIED','REPLACED','REVOKED','EXPIRED','REJECTED')),
    result_code text NOT NULL,
    accepted_decision_revision bigint NOT NULL CHECK (accepted_decision_revision >= 0),
    stream_state text NOT NULL,
    effective_until_ms bigint,
    terminal boolean NOT NULL CHECK (terminal = (state <> 'ACCEPTED_PENDING')),
    result bytea NOT NULL CHECK (octet_length(result) BETWEEN 2 AND 1024),
    result_digest text NOT NULL CHECK (result_digest ~ '^[0-9a-f]{64}$'),
    received_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (operation_id, recovery_generation, receipt_revision)
);
CREATE UNIQUE INDEX ip_ban_results_terminal
    ON ip_ban_results(operation_id, recovery_generation) WHERE terminal;
CREATE INDEX ip_ban_results_generation ON ip_ban_results(recovery_generation);

CREATE FUNCTION ip_ban_journal_immutable() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'the IP ban journal is append only' USING ERRCODE = '23514';
END $$;
CREATE TRIGGER ip_ban_commands_immutable BEFORE UPDATE OR DELETE ON ip_ban_commands
    FOR EACH ROW EXECUTE FUNCTION ip_ban_journal_immutable();
CREATE TRIGGER ip_ban_results_immutable BEFORE UPDATE OR DELETE ON ip_ban_results
    FOR EACH ROW EXECUTE FUNCTION ip_ban_journal_immutable();

-- The one result that speaks for an operation now: the highest receipt of the
-- highest generation that no restore notice has superseded. An operation without
-- a row here is still pending.
CREATE VIEW ip_ban_current_results AS
SELECT DISTINCT ON (r.operation_id)
       r.operation_id, r.recovery_generation, r.receipt_revision, r.state, r.result_code,
       r.accepted_decision_revision, r.stream_state, r.effective_until_ms, r.terminal,
       r.result, r.result_digest, r.received_at
FROM ip_ban_results r
WHERE NOT EXISTS (
    SELECT 1 FROM support_enforcement_restore_events e
    WHERE e.restored_generation <= r.recovery_generation
      AND e.new_generation > r.recovery_generation
)
ORDER BY r.operation_id, r.recovery_generation DESC, r.receipt_revision DESC;

-- The operations a restore notice reopened: a result was lost to that notice or an
-- earlier one, and no final result older than the notice survived it. Derived from
-- append-only rows, so the set of a notice does not change afterwards.
CREATE VIEW ip_ban_restore_operations AS
SELECT DISTINCT e.restore_event_id, e.new_generation, lost.operation_id
FROM support_enforcement_restore_events e
JOIN support_enforcement_restore_events cause ON cause.new_generation <= e.new_generation
JOIN ip_ban_results lost ON lost.recovery_generation >= cause.restored_generation
    AND lost.recovery_generation < cause.new_generation
WHERE NOT EXISTS (
    SELECT 1 FROM ip_ban_results kept
    WHERE kept.operation_id = lost.operation_id AND kept.terminal
      AND kept.recovery_generation < e.new_generation
      AND NOT EXISTS (
          SELECT 1 FROM support_enforcement_restore_events other
          WHERE other.new_generation <= e.new_generation
            AND other.restored_generation <= kept.recovery_generation
            AND other.new_generation > kept.recovery_generation
      )
);

-- Those still waiting for a final result of the notice's generation or a later one.
CREATE VIEW ip_ban_outstanding_restore_operations AS
SELECT o.restore_event_id, o.operation_id
FROM ip_ban_restore_operations o
WHERE NOT EXISTS (
    SELECT 1 FROM ip_ban_results r
    WHERE r.operation_id = o.operation_id AND r.terminal
      AND r.recovery_generation >= o.new_generation
);
