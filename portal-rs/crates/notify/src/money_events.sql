WITH config AS (
    SELECT coalesce($1::timestamptz, statement_timestamp()) AS as_of,
           make_interval(hours => $2) AS hold
), awaiting_payment AS (
    SELECT p.*, p.price-p.original_reserve AS due
    FROM bazaar_open_payment_windows p CROSS JOIN config cfg
    WHERE p.ends_at <= cfg.as_of AND cfg.as_of < p.deadline
), events (kind, event_key, account_id, occurred_at, listing_id, amount, deadline) AS (
    -- Only committed outcomes qualify. An event may have been fenced.
    SELECT 'payment-paid',p.id::text,p.account_id,i.created_at,p.id,NULL::bigint,NULL::timestamptz
    FROM payment_intents p JOIN invoices i ON i.intent_id=p.id AND i.account_id=p.account_id
        AND i.amount=p.amount AND i.currency=p.currency
    WHERE p.provider='test' AND p.state IN ('succeeded','refunded','chargeback')
    UNION ALL
    SELECT 'payment-failed',p.id::text,p.account_id,p.updated_at,p.id,NULL,NULL
    FROM payment_intents p
    WHERE p.provider='test' AND p.state='failed'
      AND NOT EXISTS (SELECT FROM coin_purchase_orders o WHERE o.payment_intent_id=p.id AND o.cancelled_at IS NOT NULL)
    UNION ALL
    SELECT 'payment-held',p.id::text,p.account_id,a.created_at,p.id,NULL,NULL
    FROM audit_log a JOIN payment_intents p ON p.id=a.request_id AND a.target=p.account_id::text
    WHERE a.action='coin_purchase.payment_held' AND p.provider='test'
    UNION ALL
    SELECT 'payment-held',p.id::text,p.account_id,o.updated_at,p.id,NULL,NULL
    FROM payment_intents p JOIN coin_purchase_orders o ON o.payment_intent_id=p.id
      AND o.payer_account_id=p.account_id AND o.minor_units=p.amount AND o.currency=p.currency
    WHERE p.provider='test' AND p.state='succeeded' AND o.state='processing' AND o.review_required
    UNION ALL
    SELECT 'payment-held',p.id::text,p.account_id,j.updated_at,p.id,NULL,NULL
    FROM outbox j JOIN payment_intents p ON p.id::text=j.payload->>'intent_id'
    JOIN sandbox_payment_lines l ON l.intent_id=p.id AND l.order_id IS NOT NULL
    WHERE j.kind='wallet.top_up' AND j.state='dead' AND p.state='succeeded'
      AND j.payload=jsonb_build_object('intent_id',p.id,'account_id',p.account_id,'amount',p.amount,'currency',p.currency)
      AND j.idempotency_key=coalesce((SELECT replacement.idempotency_key FROM commerce_refunds r
          JOIN outbox replacement ON replacement.kind='wallet.top_up'
           AND replacement.idempotency_key='refund-refused:' || r.operation_id::text
          WHERE r.intent_id=p.id AND r.account_id=p.account_id),p.id::text)
      AND NOT EXISTS (
        SELECT FROM wallet_operations w WHERE w.id=p.id AND w.kind='top_up')
    UNION ALL
    SELECT 'payment-refunded',p.id::text,p.account_id,p.updated_at,p.id,NULL,NULL
    FROM payment_intents p LEFT JOIN coin_purchase_orders o
      ON o.payment_intent_id=p.id AND o.payer_account_id=p.account_id
    WHERE p.provider='test' AND (p.state='refunded' OR o.code='COIN_ORDER_PARTIALLY_REFUNDED'
        OR EXISTS (SELECT FROM coin_purchase_reversals r WHERE r.order_id=o.id AND r.kind='refund' AND r.provider='test')
        OR EXISTS (SELECT FROM audit_log a WHERE a.target=o.id::text AND a.action='coin_purchase.refund_dispatched'))
    UNION ALL
    -- A browser refund can already have advanced to a chargeback.
    SELECT 'payment-refunded',p.id::text,p.account_id,e.created_at,p.id,NULL,NULL
    FROM payment_intents p JOIN LATERAL (
        SELECT min(created_at) AS created_at FROM payment_events
        WHERE intent_id=p.id AND provider='test' AND state='refunded' AND browser_reversal_digest IS NOT NULL
    ) e ON e.created_at IS NOT NULL
    WHERE p.provider='test' AND p.state='chargeback'
      AND NOT EXISTS (SELECT FROM coin_purchase_orders o WHERE o.payment_intent_id=p.id)
    UNION ALL
    SELECT 'auction-payment-due', listing_id::text, buyer, ends_at, listing_id, due, deadline
    FROM awaiting_payment
    UNION ALL
    SELECT 'auction-payment-reminder', listing_id::text, buyer, deadline - interval '24 hours',
           listing_id, due, deadline
    FROM awaiting_payment, config
    WHERE deadline <= as_of + interval '24 hours'
    UNION ALL
    SELECT 'auction-reserve-forfeited', a.listing_id::text, p.buyer, a.created_at,
           a.listing_id, a.forfeited, NULL
    FROM bazaar_auction_annulments a
    JOIN bazaar_auction_payment_windows p USING (listing_id)
    UNION ALL
    SELECT CASE WHEN a.refund_operation IS NULL THEN 'auction-no-deposit'
                ELSE 'auction-deposit-refunded' END,
           a.listing_id::text, l.owner, a.created_at, a.listing_id, refund.amount, NULL
    FROM bazaar_auction_annulments a
    JOIN bazaar_listings l ON l.id = a.listing_id
    LEFT JOIN wallet_operations refund ON refund.id = a.refund_operation
    UNION ALL
    SELECT 'recovery-hold-started', c.event_key, c.account_id, c.changed_at,
           NULL, NULL, c.changed_at + cfg.hold
    FROM wallet_credential_changes c, config cfg
    WHERE c.changed_at <= cfg.as_of AND c.changed_at > cfg.as_of - cfg.hold
    UNION ALL
    SELECT CASE a.action
             WHEN 'wallet.outgoing_frozen' THEN 'outgoing-frozen'
             WHEN 'wallet.outgoing_unfrozen' THEN 'outgoing-unfrozen'
             WHEN 'wallet.recovery_hold_lifted' THEN 'recovery-hold-lifted'
           END,
           a.id::text, target.id, a.created_at, NULL, NULL, NULL
    FROM audit_log a
    JOIN accounts target
      ON target.id = CASE WHEN pg_input_is_valid(a.target, 'uuid') THEN a.target::uuid END
    CROSS JOIN config cfg
    WHERE a.action = 'wallet.outgoing_frozen'
       OR (a.action = 'wallet.outgoing_unfrozen'
           AND a.before->>'unfrozen_at' IS NULL AND a.after->>'unfrozen_at' IS NOT NULL)
       OR (a.action = 'wallet.recovery_hold_lifted'
           AND a.after->'credential_events_lifted' > '0'::jsonb
           AND EXISTS (
               SELECT FROM wallet_credential_changes c
               JOIN wallet_lifted_credential_events lifted USING (account_id, event_key)
               WHERE c.account_id = target.id AND c.changed_at <= a.created_at
                 AND c.changed_at > a.created_at - cfg.hold
           ))
), candidates AS (
    SELECT e.*,
           -- Keep the delivery identity in email_outbox after the queue prunes its job.
           left(encode(sha256(convert_to(
               concat_ws(':', 'oteryn-notify-money-v1', e.kind, e.event_key, e.account_id), 'UTF8'
           )), 'hex'), 32)::uuid AS mail_id
    FROM events e
)
SELECT c.mail_id, c.kind, c.account_id, a.email, coalesce(a.mail_locale, a.locale),
       c.listing_id, c.amount,
       to_char(c.deadline AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS "UTC"')
FROM candidates c
JOIN accounts a ON a.id = c.account_id
WHERE a.status = 'active' AND a.email_verified_at IS NOT NULL
  AND NOT EXISTS (SELECT FROM email_outbox m WHERE m.id = c.mail_id)
  -- Payments made before this notice existed stay quiet.
  AND (c.kind NOT LIKE 'payment-%'
       OR c.occurred_at > coalesce($1::timestamptz, statement_timestamp()) - interval '7 days')
ORDER BY c.occurred_at, c.mail_id
LIMIT 100
