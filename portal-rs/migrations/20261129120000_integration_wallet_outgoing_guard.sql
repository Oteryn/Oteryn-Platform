CREATE TABLE wallet_outgoing_guards (
    account_id uuid PRIMARY KEY REFERENCES accounts(id),
    frozen_by uuid REFERENCES accounts(id),
    frozen_at timestamptz,
    freeze_reason_code text,
    freeze_note text,
    unfrozen_by uuid REFERENCES accounts(id),
    unfrozen_at timestamptz,
    CHECK ((unfrozen_by IS NULL) = (unfrozen_at IS NULL)),
    CHECK ((frozen_by IS NULL AND frozen_at IS NULL
                AND freeze_reason_code IS NULL AND freeze_note IS NULL)
        OR (frozen_by IS NOT NULL AND frozen_at IS NOT NULL
            AND freeze_reason_code IS NOT NULL AND freeze_note IS NOT NULL))
);

CREATE INDEX wallet_email_change_events_account ON account_email_changes (account_id)
    WHERE applied_at IS NOT NULL OR reverted_at IS NOT NULL;
CREATE INDEX wallet_recovery_key_events_account ON account_recovery_key_events (account_id, created_at)
    WHERE kind = 'used';
CREATE INDEX wallet_mfa_reset_events_account ON support_mfa_reset_evidence (account_id, consumed_at)
    WHERE consumed_at IS NOT NULL;

CREATE INDEX wallet_recovery_audit_events_account ON audit_log (actor, created_at)
    WHERE (target = 'mfa' AND action = 'mfa.disabled_by_recovery')
       OR (target = 'password-reset' AND action = 'identity.password_reset_completed');

CREATE INDEX wallet_staff_email_events_account ON audit_log ((target::uuid), created_at)
    WHERE action = 'players.account.edited' AND after->>'field' = 'email';

-- Read committed credential effects, including changes recorded before this migration.
CREATE VIEW wallet_credential_changes AS
    SELECT account_id, 'email-applied:' || id AS event_key, applied_at AS changed_at
    FROM account_email_changes WHERE applied_at IS NOT NULL
    UNION ALL
    SELECT account_id, 'email-reverted:' || id, reverted_at
    FROM account_email_changes WHERE reverted_at IS NOT NULL
    UNION ALL
    SELECT account_id, 'recovery-key:' || id, created_at
    FROM account_recovery_key_events WHERE kind = 'used'
    UNION ALL
    SELECT actor, 'audit:' || id, created_at
    FROM audit_log
    WHERE (target = 'mfa' AND action = 'mfa.disabled_by_recovery')
       OR (target = 'password-reset' AND action = 'identity.password_reset_completed')
    UNION ALL
    SELECT account_id, 'mfa-reset:' || id, consumed_at
    FROM support_mfa_reset_evidence WHERE consumed_at IS NOT NULL
    UNION ALL
    SELECT target::uuid, 'audit:' || id, created_at
    FROM audit_log WHERE action = 'players.account.edited' AND after->>'field' = 'email';

-- Record the events staff saw under the account lock. An event from a
-- transaction that started earlier can still commit after the lift.
CREATE TABLE wallet_lifted_credential_events (
    account_id uuid NOT NULL REFERENCES accounts(id),
    event_key text NOT NULL,
    PRIMARY KEY (account_id, event_key)
);

ALTER TABLE wallet_operations DROP CONSTRAINT wallet_operations_kind_check;
ALTER TABLE wallet_operations ADD CONSTRAINT wallet_operations_kind_check CHECK
    (kind IN ('transfer','adjustment','reserve','release','capture','store_purchase','top_up',
              'reward','staff_grant','settlement','debt_settlement','pass_purchase',
              'card_set_purchase','transfer_reversal'));

CREATE TABLE wallet_transfer_reversals (
    id uuid PRIMARY KEY REFERENCES wallet_operations(id),
    transfer_id uuid NOT NULL UNIQUE REFERENCES wallet_transfers(id),
    actor_id uuid NOT NULL REFERENCES accounts(id),
    debt_id uuid NOT NULL UNIQUE DEFAULT uuidv7(),
    debited bigint NOT NULL CHECK (debited >= 0),
    created_at timestamptz NOT NULL DEFAULT now()
);
CREATE TRIGGER wallet_transfer_reversals_immutable BEFORE UPDATE OR DELETE OR TRUNCATE
    ON wallet_transfer_reversals FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();

CREATE INDEX wallet_transfer_reversal_accounts ON wallet_operations(counterparty_id)
    WHERE kind = 'transfer_reversal';

CREATE OR REPLACE VIEW coin_outstanding_debts AS
    SELECT r.id AS reversal_id,
           r.order_id,
           r.payer_account_id AS account_id,
           r.created_at,
           r.coins - r.debited - COALESCE(
               (SELECT SUM(s.coins) FROM coin_debt_settlements s WHERE s.reversal_id = r.id), 0
           )::bigint AS owed
    FROM coin_purchase_reversals r
    WHERE r.outcome = 'held'
    UNION ALL
    SELECT r.debt_id, NULL::uuid, o.counterparty_id, r.created_at,
           o.amount - r.debited - COALESCE(
               (SELECT SUM(s.coins) FROM coin_debt_settlements s WHERE s.reversal_id = r.debt_id), 0
           )::bigint
    FROM wallet_operations o JOIN wallet_transfer_reversals r ON r.id = o.id
    WHERE o.kind = 'transfer_reversal' AND r.debited < o.amount;
