-- Give each payer debt the order of the committed clawback that created it.
-- The first capture recovery is already represented by coin_purchase_reversals.
CREATE OR REPLACE VIEW coin_outstanding_debts AS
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
    FROM browser_topup_reversals r WHERE r.coins > r.debited;

-- Repair pre-credit Stripe losses whose verified journal already covers the
-- capture. The undelivered order remains in the existing review workflow.
WITH full_losses AS (
    SELECT o.id, o.payment_intent_id,
           CASE WHEN bool_or(r.phase='lost') THEN 'chargeback' ELSE 'refunded' END AS state
    FROM coin_purchase_orders o
    JOIN payment_intents p ON p.id=o.payment_intent_id AND p.provider='stripe' AND p.state='succeeded'
        AND p.account_id=o.payer_account_id AND p.amount=o.minor_units AND p.currency=o.currency
    JOIN coin_capture_reversals r ON r.order_id=o.id AND r.payer=o.payer_account_id
    WHERE o.receipt_id IS NULL AND o.state='processing' AND o.environment LIKE 'stripe:%'
      AND r.phase IN ('refund','lost')
    GROUP BY o.id
    HAVING MAX(r.minor_units) >= o.minor_units
        OR (bool_or(r.dispute_debit_proven)
            AND MAX(r.minor_units) FILTER (WHERE r.phase='refund')::numeric
                + MAX(r.minor_units) FILTER (WHERE r.phase='lost') >= o.minor_units)
), repaired AS (
    UPDATE payment_intents p SET state=f.state, updated_at=now()
    FROM full_losses f WHERE p.id=f.payment_intent_id AND p.state='succeeded'
    RETURNING f.id
)
UPDATE coin_purchase_orders o SET code='COIN_ORDER_REVERSAL_REVIEW_REQUIRED',
    review_required=true, revision=revision+1, updated_at=now()
FROM repaired r WHERE o.id=r.id;

-- Unfinished windows and typed provider readbacks survive worker lease expiry.
-- Completion removes the staging data in the same transaction as the findings.
CREATE TABLE payment_reconciliation_pending (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    environment text NOT NULL,
    merchant text NOT NULL,
    window_start timestamptz NOT NULL,
    window_end timestamptz NOT NULL,
    UNIQUE (environment,merchant),
    CHECK (window_start < window_end)
);

CREATE TABLE payment_reconciliation_readbacks (
    scan_id uuid NOT NULL REFERENCES payment_reconciliation_pending(id) ON DELETE CASCADE,
    resource text NOT NULL,
    response jsonb NOT NULL,
    PRIMARY KEY (scan_id,resource)
);
