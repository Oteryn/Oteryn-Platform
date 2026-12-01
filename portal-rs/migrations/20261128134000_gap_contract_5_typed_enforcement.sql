-- Character penalties are independent of the legacy admission sanction table.
CREATE TABLE support_enforcement_decisions (
    id uuid PRIMARY KEY CHECK (uuid_extract_version(id) = 7),
    account_id uuid NOT NULL REFERENCES accounts(id),
    character_id uuid NOT NULL CHECK (uuid_extract_version(character_id) = 7),
    profile text NOT NULL CHECK (profile IN ('MUTE', 'JAIL')),
    revision bigint NOT NULL CHECK (revision > 0),
    command_revision bigint CHECK (command_revision BETWEEN 1 AND revision),
    local_only boolean NOT NULL CHECK (local_only OR command_revision IS NOT NULL),
    revoked boolean NOT NULL,
    effective_at_ms bigint NOT NULL CHECK (effective_at_ms > 0),
    expires_at_ms bigint NOT NULL CHECK (expires_at_ms > effective_at_ms),
    policy_revision bigint NOT NULL CHECK (policy_revision > 0),
    reason_code integer NOT NULL CHECK (reason_code BETWEEN 1 AND 65535),
    public_reason text NOT NULL CHECK (octet_length(public_reason) BETWEEN 1 AND 120
        AND public_reason !~ U&'[[:cntrl:]\0080-\009f]'),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp()
);
CREATE INDEX support_enforcement_decisions_account ON support_enforcement_decisions(account_id);
CREATE INDEX support_enforcement_decisions_queue ON support_enforcement_decisions(created_at DESC, id DESC);

CREATE UNIQUE INDEX support_enforcement_decision_request
    ON audit_log(request_id) WHERE action = 'support.typed_enforcement_decided';

-- The typed writer publishes appeal revisions explicitly so it can attach
-- the corresponding command and audit. Preserve the trigger for older kinds.
ALTER TABLE support_appeal_workflows
    ADD COLUMN typed_enforcement boolean NOT NULL DEFAULT false;
CREATE OR REPLACE TRIGGER support_sanction_export_appeal
    AFTER INSERT OR UPDATE ON support_appeal_workflows
    FOR EACH ROW WHEN (NOT NEW.typed_enforcement)
    EXECUTE FUNCTION support_sanction_export_appeal();

CREATE VIEW support_staff_sanctions AS
    SELECT id, account_id, lock_version, public_reason AS title, status, category,
           effective_at, expires_at, moderator_notes, created_at
    FROM sanctions
    UNION ALL
    SELECT id, account_id, revision,
           profile || ' · ' || public_reason
               || CASE WHEN local_only THEN ' (Not enforced in game)' ELSE '' END,
           CASE WHEN revoked THEN 'revoked'
                WHEN expires_at_ms <= extract(epoch FROM statement_timestamp()) * 1000 THEN 'expired'
                ELSE 'active' END,
           profile, to_timestamp(effective_at_ms::double precision / 1000),
           to_timestamp(expires_at_ms::double precision / 1000), NULL::text, created_at
    FROM support_enforcement_decisions;
