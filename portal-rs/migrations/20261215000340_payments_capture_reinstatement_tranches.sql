-- A surviving reversal can carry a rounding increment from a different
-- dispute. Its liability may therefore be compensated by more than one win.
CREATE TABLE coin_capture_reinstatement_tranches (
    reversal_id uuid NOT NULL,
    reinstatement_id uuid NOT NULL REFERENCES stripe_dispute_reinstatements(id),
    gross bigint NOT NULL CHECK (gross > 0),
    waived bigint NOT NULL CHECK (waived BETWEEN 0 AND gross),
    PRIMARY KEY (reversal_id, reinstatement_id)
);
CREATE TRIGGER coin_capture_reinstatement_tranches_immutable
    BEFORE UPDATE OR DELETE OR TRUNCATE ON coin_capture_reinstatement_tranches
    FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();

CREATE VIEW coin_reversal_compensation_totals AS
SELECT reversal_id, sum(gross)::bigint AS gross, sum(waived)::bigint AS waived
FROM (
    SELECT reversal_id, gross, waived FROM coin_reversal_compensations
    UNION ALL
    SELECT reversal_id, gross, waived FROM coin_capture_reinstatement_tranches
) entries GROUP BY reversal_id;

-- Record the exact rounding offset for new seller tranches, including any
-- prior reinstatements. Existing tranches retain their historical evidence.
ALTER TABLE bazaar_capture_reversal_allocations
    ADD COLUMN gross_before bigint CHECK (gross_before >= 0);

CREATE INDEX wallet_operations_dispute_reinstatements ON wallet_operations(reference_id)
    WHERE kind='adjustment' AND reason='stripe-dispute-reinstatement';

CREATE OR REPLACE VIEW coin_outstanding_debts AS
SELECT d.reversal_id, d.order_id, d.account_id, d.created_at,
       d.owed - COALESCE(c.waived, 0) AS owed
FROM (
SELECT r.id AS reversal_id, r.order_id, r.payer_account_id AS account_id, r.created_at,
           r.coins - r.debited - r.bazaar_allocated - COALESCE(
               (SELECT SUM(s.coins) FROM coin_debt_settlements s WHERE s.reversal_id = r.id), 0
           )::bigint AS owed
    FROM coin_purchase_reversals r WHERE r.outcome = 'held'
    UNION ALL
    SELECT r.debt_id, NULL::uuid, o.counterparty_id, r.created_at,
           o.amount - r.debited - COALESCE(
               (SELECT SUM(s.coins) FROM coin_debt_settlements s WHERE s.reversal_id = r.debt_id), 0
           )::bigint
    FROM wallet_operations o JOIN wallet_transfer_reversals r ON r.id = o.id
    WHERE o.kind = 'transfer_reversal' AND r.debited < o.amount
    UNION ALL
    SELECT a.id, NULL::uuid, a.seller, a.created_at,
           a.net - a.debited - COALESCE(
               (SELECT SUM(s.coins) FROM coin_debt_settlements s WHERE s.reversal_id = a.id), 0
           )::bigint
    FROM bazaar_chargeback_allocations a WHERE a.net > a.debited
    UNION ALL
    SELECT r.id, NULL::uuid, r.payer, r.created_at,
           r.coins - r.allocated - r.debited - COALESCE(
               (SELECT SUM(s.coins) FROM coin_debt_settlements s WHERE s.reversal_id = r.id), 0
           )::bigint
    FROM coin_capture_reversals r WHERE r.coins > r.allocated + r.debited
      AND NOT EXISTS (SELECT FROM coin_purchase_reversals first WHERE first.id=r.id)
    UNION ALL
    SELECT a.id, NULL::uuid, a.seller, a.created_at,
           a.net - a.debited - COALESCE(
               (SELECT SUM(s.coins) FROM coin_debt_settlements s WHERE s.reversal_id = a.id), 0
           )::bigint
    FROM bazaar_capture_reversal_allocations a WHERE a.net > a.debited
    UNION ALL
    SELECT r.id, NULL::uuid, r.payer, r.created_at,
           r.coins - r.debited - COALESCE(
               (SELECT SUM(s.coins) FROM coin_debt_settlements s WHERE s.reversal_id = r.id), 0
           )::bigint
    FROM browser_topup_reversals r WHERE r.coins > r.debited
) d LEFT JOIN coin_reversal_compensation_totals c USING (reversal_id);
