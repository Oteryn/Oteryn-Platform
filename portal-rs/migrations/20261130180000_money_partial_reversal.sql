-- Preserve the order-level reversal record used by existing Bazaar custody
-- reconciliation. The signed capture journal holds the incremental effects.
ALTER TABLE coin_purchase_reversals ADD COLUMN partial boolean NOT NULL DEFAULT false;
ALTER TABLE stripe_checkouts ADD COLUMN charge_id text UNIQUE;

CREATE TABLE coin_capture_reversals (
    id uuid PRIMARY KEY,
    order_id uuid NOT NULL REFERENCES coin_purchase_orders(id),
    event_id text NOT NULL UNIQUE REFERENCES stripe_events(event_id),
    payer uuid NOT NULL REFERENCES wallet_accounts(account_id),
    phase text NOT NULL CHECK (phase IN ('refund','open','won','lost')),
    dispute_id text,
    dispute_debit_proven boolean NOT NULL CHECK (NOT dispute_debit_proven OR phase='lost'),
    CHECK ((phase = 'refund') = (dispute_id IS NULL)),
    minor_units bigint NOT NULL CHECK (minor_units > 0),
    coins bigint NOT NULL CHECK (coins >= 0),
    allocated bigint NOT NULL CHECK (allocated BETWEEN 0 AND coins),
    debited bigint NOT NULL CHECK (debited BETWEEN 0 AND coins - allocated),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp()
);
CREATE INDEX coin_capture_reversals_order ON coin_capture_reversals(order_id);
CREATE INDEX coin_capture_reversals_payer ON coin_capture_reversals(payer,created_at);
CREATE TRIGGER coin_capture_reversals_immutable BEFORE UPDATE OR DELETE OR TRUNCATE
    ON coin_capture_reversals FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();

-- A loss awaiting proof still disqualifies trust.
ALTER TABLE stripe_events
    ADD COLUMN pending_loss_order uuid REFERENCES coin_purchase_orders(id),
    ADD COLUMN pending_loss_dispute text,
    ADD COLUMN pending_loss_amount bigint,
    ADD CHECK ((pending_loss_order IS NULL) = (pending_loss_dispute IS NULL)
               AND (pending_loss_order IS NULL) = (pending_loss_amount IS NULL)
               AND pending_loss_amount > 0);
CREATE INDEX stripe_events_pending_loss ON stripe_events(pending_loss_order)
    WHERE pending_loss_order IS NOT NULL;

CREATE TABLE bazaar_capture_reversal_allocations (
    id uuid PRIMARY KEY,
    reversal_id uuid NOT NULL REFERENCES coin_capture_reversals(id) DEFERRABLE INITIALLY DEFERRED,
    sale_allocation_id uuid NOT NULL REFERENCES wallet_bazaar_sale_allocations(id),
    seller uuid NOT NULL REFERENCES wallet_accounts(account_id),
    gross bigint NOT NULL CHECK (gross > 0),
    net bigint NOT NULL CHECK (net BETWEEN 0 AND gross),
    commission bigint GENERATED ALWAYS AS (gross-net) STORED,
    debited bigint NOT NULL CHECK (debited BETWEEN 0 AND net),
    debit_operation_id uuid UNIQUE REFERENCES wallet_operations(id),
    CHECK ((debit_operation_id IS NOT NULL) = (debited > 0)),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    UNIQUE (sale_allocation_id, reversal_id)
);
CREATE INDEX bazaar_capture_reversal_allocations_seller ON bazaar_capture_reversal_allocations(seller,created_at);
CREATE INDEX bazaar_capture_reversal_allocations_reversal ON bazaar_capture_reversal_allocations(reversal_id);
CREATE TRIGGER bazaar_capture_reversal_allocations_immutable BEFORE UPDATE OR DELETE OR TRUNCATE
    ON bazaar_capture_reversal_allocations FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();

ALTER TABLE payment_events ADD COLUMN browser_reversal_digest bytea
    CHECK (octet_length(browser_reversal_digest) = 32);

CREATE TABLE browser_topup_reversals (
    id uuid PRIMARY KEY REFERENCES payment_events(id),
    intent_id uuid NOT NULL UNIQUE REFERENCES wallet_operations(id),
    receipt_id uuid NOT NULL UNIQUE REFERENCES invoices(id),
    payer uuid NOT NULL REFERENCES wallet_accounts(account_id),
    coins bigint NOT NULL CHECK (coins > 0),
    debited bigint NOT NULL CHECK (debited BETWEEN 0 AND coins),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp()
);
CREATE INDEX browser_topup_reversals_payer ON browser_topup_reversals(payer,created_at);
CREATE TRIGGER browser_topup_reversals_immutable BEFORE UPDATE OR DELETE OR TRUNCATE
    ON browser_topup_reversals FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();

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
    FROM browser_topup_reversals r WHERE r.coins > r.debited;
