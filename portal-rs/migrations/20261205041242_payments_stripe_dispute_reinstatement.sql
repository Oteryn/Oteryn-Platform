-- Retain the loss, debt settlements and Wallet debits as immutable evidence.
-- A won dispute records a separate compensating effect.
CREATE TABLE stripe_dispute_credit_compensations (
    id uuid PRIMARY KEY,
    order_id uuid NOT NULL REFERENCES coin_purchase_orders(id),
    dispute_id text NOT NULL,
    event_id text NOT NULL UNIQUE REFERENCES stripe_events(event_id),
    coins bigint NOT NULL CHECK (coins >= 0),
    UNIQUE (order_id, dispute_id)
);
CREATE TRIGGER stripe_dispute_credit_compensations_immutable BEFORE UPDATE OR DELETE OR TRUNCATE
    ON stripe_dispute_credit_compensations FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();

CREATE TABLE coin_reversal_compensations (
    reversal_id uuid PRIMARY KEY,
    reinstatement_id uuid NOT NULL REFERENCES stripe_dispute_credit_compensations(id),
    gross bigint NOT NULL CHECK (gross > 0),
    waived bigint NOT NULL CHECK (waived BETWEEN 0 AND gross)
);
CREATE TRIGGER coin_reversal_compensations_immutable BEFORE UPDATE OR DELETE OR TRUNCATE
    ON coin_reversal_compensations FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();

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
    SELECT r.id, r.order_id, r.payer, r.created_at,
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
) d LEFT JOIN coin_reversal_compensations c USING (reversal_id);
