-- Recover qualified full reversals that took the old native pre-credit path.
-- Bind each immutable payment event to its signed inbox record and capture.
WITH verified AS MATERIALIZED (
    SELECT o.id AS order_id, i.id AS intent_id, c.minor_units,
           o.payer_account_id AS payer, o.state AS old_state,
           p.provider_event_id AS event_id, e.body_sha256,
           d.dispute_id, COALESCE((e.effect#>>'{action,Dispute,debit_proven}')::boolean,false) AS proven
    FROM coin_purchase_orders o
    JOIN coin_purchase_reversals r ON r.order_id=o.id
    JOIN payment_intents i ON i.id=o.payment_intent_id AND i.provider='stripe'
       AND i.account_id=o.payer_account_id AND i.amount=o.minor_units AND i.currency=o.currency
    JOIN stripe_capture_evidence c ON c.order_id=o.id AND c.environment=o.environment
       AND c.minor_units=i.amount AND c.currency=i.currency
    JOIN stripe_checkout_requests q ON q.order_id=o.id AND q.environment=c.environment
       AND q.merchant=c.merchant AND q.status='bound'
    JOIN stripe_checkouts s ON s.order_id=o.id AND s.payment_intent=c.payment_intent
       AND s.session_id=i.provider_reference
    JOIN payment_events p ON p.intent_id=i.id AND p.provider=i.provider AND p.state=i.state
    JOIN stripe_verified_events e ON e.environment=c.environment AND e.merchant=c.merchant
       AND p.provider_event_id='stripe:' || encode(sha256(convert_to(
            format('[%s,%s,%s]',to_json(e.environment),to_json(e.merchant),to_json(e.event_id)),
            'UTF8')),'hex')
       AND e.outcome='applied' AND e.effect->>'payment_intent'=c.payment_intent
       AND e.effect#>>'{amount,currency}'=c.currency
       AND e.effect#>>'{amount,minor_units}'=c.minor_units::text
    LEFT JOIN stripe_dispute_revisions d ON d.environment=e.environment AND d.merchant=e.merchant
       AND d.event_id=e.event_id AND d.order_id=o.id AND d.capture_id=c.capture_id
       AND d.status='lost' AND d.minor_units=c.minor_units AND d.currency=c.currency
    WHERE o.receipt_id IS NULL AND r.provider='stripe' AND r.outcome='fenced'
      AND r.debited=0 AND NOT r.partial AND r.payer_account_id=o.payer_account_id
      AND r.coins=o.coins
      AND NOT EXISTS (SELECT FROM invoices WHERE intent_id=i.id)
      AND NOT EXISTS (SELECT FROM wallet_operations WHERE id=i.id)
      AND NOT EXISTS (SELECT FROM wallet_purchase_lots WHERE purchase_id=o.id)
      AND (
          (i.state='chargeback' AND d.dispute_id IS NOT NULL
           AND (r.kind='refund' OR r.provider_event_id=p.provider_event_id)
           AND NOT EXISTS (SELECT FROM coin_capture_reversals loss WHERE loss.order_id=o.id
                           AND loss.dispute_id=d.dispute_id AND loss.phase='lost'))
          OR
          (i.state='refunded' AND o.state='processing' AND o.review_required
           AND o.code='COIN_ORDER_REVERSAL_REVIEW_REQUIRED'
           AND r.kind='refund' AND r.provider_event_id=p.provider_event_id AND e.kind='charge.refunded'
           AND e.effect#>>'{action,Refund,capture}'=c.capture_id
           AND e.effect#>>'{action,Refund,charge_amount}'=c.minor_units::text
           AND EXISTS (SELECT FROM stripe_pre_credit_refunds WHERE order_id=o.id AND outcome='refused'))
      )
), journaled AS (
    INSERT INTO stripe_events(event_id,body_sha256,outcome)
    SELECT event_id,body_sha256,'applied' FROM verified WHERE dispute_id IS NOT NULL
    ON CONFLICT (event_id) DO UPDATE SET outcome='applied'
        WHERE stripe_events.body_sha256=EXCLUDED.body_sha256
    RETURNING event_id
), losses AS (
    INSERT INTO coin_capture_reversals(id,order_id,event_id,payer,phase,dispute_id,
                                      minor_units,coins,allocated,debited,dispute_debit_proven)
    SELECT uuidv7(),v.order_id,v.event_id,v.payer,'lost',v.dispute_id,v.minor_units,0,0,0,v.proven
    FROM verified v JOIN journaled USING(event_id)
    ON CONFLICT (event_id) DO NOTHING
    RETURNING order_id
), repaired AS (
    UPDATE coin_purchase_orders o
    SET state=CASE WHEN v.dispute_id IS NULL THEN 'refunded' ELSE 'chargeback' END,
        code=CASE WHEN v.dispute_id IS NULL THEN 'COIN_ORDER_REFUNDED_BEFORE_CREDIT'
                  ELSE 'COIN_ORDER_CHARGEBACK_BEFORE_CREDIT' END,
        checkout_url=NULL, review_required=false, revision=revision+1, updated_at=now()
    FROM verified v
    WHERE o.id=v.order_id AND (v.dispute_id IS NULL OR EXISTS (SELECT FROM losses WHERE order_id=o.id))
      AND o.state<>CASE WHEN v.dispute_id IS NULL THEN 'refunded' ELSE 'chargeback' END
    RETURNING o.id,v.intent_id,v.old_state,o.state
)
INSERT INTO audit_log(action,target,before,after,request_id)
SELECT 'coin_purchase.pre_credit_reversal_reconciled',id::text,
       jsonb_build_object('state',old_state),jsonb_build_object('state',state),intent_id
FROM repaired;
