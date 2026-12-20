-- Journal full Stripe dispute losses recorded through the native pre-credit path.
-- The scoped event key binds the payment event to the verified Stripe inbox.
WITH verified AS MATERIALIZED (
    SELECT o.id AS order_id, o.payer_account_id AS payer, o.state AS old_state,
           i.id AS intent_id, p.provider_event_id AS event_id, e.body_sha256,
           d.dispute_id, d.minor_units, d.currency, d.capture_id, d.provider_time,
           d.environment, d.merchant,
           (e.effect#>>'{action,Dispute,debit_proven}' = 'true') IS TRUE AS debit_proven
    FROM coin_purchase_orders o
    JOIN payment_intents i ON i.id = o.payment_intent_id AND i.provider = 'stripe'
       AND i.account_id = o.payer_account_id AND i.amount = o.minor_units AND i.currency = o.currency
    JOIN stripe_capture_evidence c ON c.order_id = o.id AND c.environment = o.environment
       AND c.minor_units = i.amount AND c.currency = i.currency
    JOIN stripe_checkout_requests q ON q.order_id = o.id AND q.environment = c.environment
       AND q.merchant = c.merchant AND q.status = 'bound'
    JOIN stripe_checkouts s ON s.order_id = o.id AND s.payment_intent = c.payment_intent
       AND s.session_id = i.provider_reference
    JOIN payment_events p ON p.intent_id = i.id AND p.provider = i.provider AND p.state = i.state
    JOIN stripe_dispute_revisions d ON d.order_id = o.id AND d.payer = o.payer_account_id
       AND d.environment = c.environment AND d.merchant = c.merchant AND d.capture_id = c.capture_id
       AND d.status = 'lost' AND d.minor_units = c.minor_units AND d.currency = c.currency
    JOIN stripe_verified_events e ON e.environment = d.environment AND e.merchant = d.merchant
       AND e.event_id = d.event_id AND e.outcome = 'applied'
       AND e.effect->>'payment_intent' = c.payment_intent
       AND e.effect#>>'{amount,currency}' = c.currency
       AND e.effect#>>'{amount,minor_units}' = c.minor_units::text
       AND e.effect#>>'{action,Dispute,capture}' = c.capture_id
       AND e.effect#>>'{action,Dispute,id}' = d.dispute_id
       AND e.effect#>>'{action,Dispute,status}' = 'lost'
       AND p.provider_event_id = 'stripe:' || encode(sha256(convert_to(
           format('[%s,%s,%s]', to_json(e.environment), to_json(e.merchant), to_json(e.event_id)),
           'UTF8')), 'hex')
    JOIN coin_purchase_reversals r ON r.order_id = o.id AND r.payer_account_id = o.payer_account_id
       AND r.provider = 'stripe' AND r.outcome = 'fenced' AND NOT r.partial
       AND r.debited = 0 AND r.coins = o.coins
       AND (r.kind = 'refund' OR (r.kind = 'chargeback' AND r.provider_event_id = p.provider_event_id))
    WHERE i.state = 'chargeback' AND o.receipt_id IS NULL
      AND o.environment IN ('stripe:testing', 'stripe:preprod', 'stripe:production')
      AND ((o.state = 'processing' AND o.review_required
            AND o.code = 'COIN_ORDER_REVERSAL_REVIEW_REQUIRED')
           OR o.state = 'refunded' OR o.state = 'chargeback')
      AND NOT EXISTS (SELECT FROM invoices WHERE intent_id = i.id)
      AND NOT EXISTS (SELECT FROM wallet_operations WHERE id = i.id)
      AND NOT EXISTS (SELECT FROM wallet_purchase_lots WHERE purchase_id = o.id)
      AND NOT EXISTS (SELECT FROM coin_capture_reversals loss
                      WHERE loss.order_id = o.id AND loss.dispute_id = d.dispute_id AND loss.phase = 'lost')
      AND NOT EXISTS (SELECT FROM stripe_dispute_reinstatements w
                      WHERE w.order_id = o.id AND w.loss_record->>'provider_event_id' = p.provider_event_id)
), journaled AS (
    INSERT INTO stripe_events(event_id,body_sha256,outcome)
    SELECT event_id,body_sha256,'applied' FROM verified
    ON CONFLICT (event_id) DO UPDATE SET outcome = 'applied'
        WHERE stripe_events.body_sha256 = EXCLUDED.body_sha256
    RETURNING event_id
), losses AS (
    INSERT INTO coin_capture_reversals(id,order_id,event_id,payer,phase,dispute_id,
                                      minor_units,coins,allocated,debited,dispute_debit_proven)
    SELECT uuidv7(),v.order_id,v.event_id,v.payer,'lost',v.dispute_id,v.minor_units,0,0,0,v.debit_proven
    FROM verified v JOIN journaled USING (event_id)
    ON CONFLICT (event_id) DO NOTHING
    RETURNING order_id,event_id
), requeued AS (
    -- Recover only ignored wins paired with a loss repaired by this migration.
    UPDATE stripe_verified_events e
    SET outcome = 'pending', retry_at = clock_timestamp()
    FROM verified v JOIN losses l USING (order_id,event_id)
    JOIN stripe_dispute_revisions w ON w.order_id = v.order_id
       AND w.environment = v.environment AND w.merchant = v.merchant AND w.payer = v.payer
       AND w.dispute_id = v.dispute_id AND w.capture_id = v.capture_id
       AND w.minor_units = v.minor_units AND w.currency = v.currency
       AND w.status = 'won' AND w.provider_time > v.provider_time
    WHERE e.environment = w.environment AND e.merchant = w.merchant AND e.event_id = w.event_id
      AND e.outcome = 'ignored'
), repaired AS (
    UPDATE coin_purchase_orders o
    SET state = 'chargeback', code = 'COIN_ORDER_CHARGEBACK_BEFORE_CREDIT',
        checkout_url = NULL, review_required = false, revision = revision + 1, updated_at = now()
    FROM verified v JOIN losses l USING (order_id,event_id)
    WHERE o.id = v.order_id AND o.state <> 'chargeback'
    RETURNING o.id,v.intent_id,v.old_state
)
INSERT INTO audit_log(action,target,before,after,request_id)
SELECT 'coin_purchase.pre_credit_reversal_reconciled',id::text,
       jsonb_build_object('state',old_state),'{"state":"chargeback"}',intent_id
FROM repaired;
