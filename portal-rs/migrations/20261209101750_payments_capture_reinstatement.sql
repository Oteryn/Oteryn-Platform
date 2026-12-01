-- Preserve the first top-up and its invoice when later Stripe evidence releases
-- more of the captured principal into the same maturity lot.
ALTER TABLE wallet_purchase_lots ADD COLUMN reinstated bigint NOT NULL DEFAULT 0
    CHECK (reinstated BETWEEN 0 AND credited);
-- Keep credited as the effective lot capacity for workers rolled back after a
-- release. The original top-up operation and credited - reinstated agree.
DROP TRIGGER wallet_purchase_lot_evidence_immutable ON wallet_purchase_lots;
CREATE TRIGGER wallet_purchase_lot_evidence_immutable
    BEFORE UPDATE OF purchase_id, account_id, credit_operation_id, provider, capture_id,
        method_code, sandbox, purchased_at, matures_at, hold_days, policy_revision
    ON wallet_purchase_lots FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();

CREATE FUNCTION wallet_prove_stripe_lot_reinstatement() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.provider <> 'stripe' OR NEW.reinstated <= OLD.reinstated
       OR NEW.credited - OLD.credited <> NEW.reinstated - OLD.reinstated
       OR NOT EXISTS (
          SELECT FROM coin_purchase_orders o
          WHERE o.id=OLD.purchase_id AND o.payer_account_id=OLD.account_id
            AND o.payment_intent_id=OLD.credit_operation_id AND o.receipt_id IS NOT NULL
            AND NEW.credited<=o.coins
       )
       OR NEW.reinstated <> (
          SELECT COALESCE(sum(operation.amount),0)
          FROM wallet_operations operation JOIN stripe_dispute_reinstatements w ON w.id=operation.id
          WHERE w.order_id=OLD.purchase_id AND operation.account_id=OLD.account_id
            AND operation.reference_id=OLD.purchase_id AND operation.kind='adjustment'
            AND operation.reason='stripe-withheld-principal-released'
            AND operation.amount BETWEEN 1 AND w.coins
       )
    THEN
        RAISE EXCEPTION 'purchase lot credit requires verified Stripe reinstatement' USING ERRCODE='23514';
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER wallet_purchase_lot_reinstatement_proof BEFORE UPDATE OF credited,reinstated
    ON wallet_purchase_lots FOR EACH ROW EXECUTE FUNCTION wallet_prove_stripe_lot_reinstatement();

-- Preserve the old single-row-per-liability read contract across rollback.
-- The retained journal records each win's contribution independently.
ALTER TABLE coin_reversal_compensations RENAME TO coin_reversal_compensation_entries;
ALTER TABLE coin_reversal_compensation_entries DROP CONSTRAINT coin_reversal_compensations_pkey;
ALTER TABLE coin_reversal_compensation_entries ADD PRIMARY KEY (reversal_id, reinstatement_id);

CREATE VIEW coin_reversal_compensations AS
SELECT reversal_id, (array_agg(reinstatement_id ORDER BY reinstatement_id))[1] AS reinstatement_id,
       sum(gross)::bigint AS gross, sum(waived)::bigint AS waived
FROM coin_reversal_compensation_entries GROUP BY reversal_id;

CREATE FUNCTION coin_record_reversal_compensation() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO coin_reversal_compensation_entries(reversal_id,reinstatement_id,gross,waived)
    VALUES(NEW.reversal_id,NEW.reinstatement_id,NEW.gross,NEW.waived);
    RETURN NEW;
END;
$$;
CREATE TRIGGER coin_record_reversal_compensation INSTEAD OF INSERT ON coin_reversal_compensations
    FOR EACH ROW EXECUTE FUNCTION coin_record_reversal_compensation();
ALTER TABLE bazaar_capture_reversal_allocations ADD COLUMN gross_before bigint CHECK (gross_before >= 0);

-- Retain the exact legacy fence for audit and export after replacing it with
-- a capture loss identified by the same authenticated provider event.
CREATE TABLE stripe_retired_dispute_fences (LIKE coin_purchase_reversals INCLUDING ALL);
ALTER TABLE stripe_retired_dispute_fences ADD FOREIGN KEY (order_id) REFERENCES coin_purchase_orders(id);
CREATE TRIGGER stripe_retired_dispute_fences_immutable BEFORE UPDATE OR DELETE OR TRUNCATE
    ON stripe_retired_dispute_fences FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();

CREATE VIEW coin_purchase_reversal_history AS
SELECT * FROM coin_purchase_reversals
UNION ALL
SELECT * FROM stripe_retired_dispute_fences;

CREATE FUNCTION stripe_scoped_provider_event_id(environment text, merchant text, event_id text)
RETURNS text LANGUAGE sql IMMUTABLE STRICT AS $$
    SELECT 'stripe:' || encode(sha256(convert_to(
        '[' || to_json(environment)::text || ',' || to_json(merchant)::text || ','
            || to_json(event_id)::text || ']', 'UTF8')), 'hex')
$$;

CREATE INDEX stripe_verified_events_ignored_refund_intent
    ON stripe_verified_events(environment,merchant,(effect->>'payment_intent'))
    WHERE kind='charge.refunded' AND outcome='ignored';

CREATE VIEW stripe_legacy_dispute_fences AS
SELECT r.id, r.order_id, r.provider_event_id, r.created_at, d.dispute_id,
       d.minor_units, d.environment, d.merchant, d.event_id, e.body_sha256,
       (e.effect->'action'->'Dispute'->>'debit_proven')::boolean AS debit_proven
FROM coin_purchase_reversals r
JOIN coin_purchase_orders o ON o.id=r.order_id
JOIN stripe_capture_evidence c ON c.order_id=r.order_id AND c.environment=o.environment
JOIN stripe_dispute_revisions d ON d.order_id=c.order_id AND d.environment=c.environment
    AND d.merchant=c.merchant AND d.capture_id=c.capture_id AND d.payer=r.payer_account_id
    AND d.status='lost' AND d.minor_units=c.minor_units AND d.currency=c.currency
JOIN stripe_verified_events e ON e.environment=d.environment AND e.merchant=d.merchant AND e.event_id=d.event_id
JOIN payment_events p ON p.provider=r.provider AND p.provider_event_id=r.provider_event_id
    AND p.intent_id=o.payment_intent_id AND p.state='chargeback'
WHERE r.kind='chargeback' AND r.provider='stripe' AND r.outcome='fenced' AND NOT r.partial
  AND o.receipt_id IS NULL AND o.payer_account_id=r.payer_account_id
  AND c.minor_units=o.minor_units AND c.currency=o.currency
  AND e.outcome='applied'
  AND r.provider_event_id=stripe_scoped_provider_event_id(d.environment,d.merchant,d.event_id);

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
) d LEFT JOIN coin_reversal_compensations c USING (reversal_id);
