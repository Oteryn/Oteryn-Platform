-- The browser reads this predicate from its snapshot. Booking also uses it
-- after taking the wallet lock and the Stripe financial evidence lock.
CREATE FUNCTION coin_refund_has_open_stripe_dispute(target_order uuid, target_merchant text)
RETURNS boolean LANGUAGE sql STABLE AS $$
    SELECT COALESCE((
        SELECT EXISTS (
            WITH revisions AS (
                SELECT d.dispute_id,d.status,d.provider_time,d.event_id
                FROM stripe_dispute_revisions d
                WHERE d.order_id=c.order_id AND d.capture_id=c.capture_id
                  AND d.environment=c.environment AND d.merchant=c.merchant
                UNION ALL
                SELECT d->>'id',d->>'status',to_timestamp((d->>'timestamp')::double precision),e.event_id
                FROM stripe_verified_events e
                CROSS JOIN LATERAL (SELECT e.effect->'action'->'Dispute' AS d) effect
                WHERE e.environment=c.environment AND e.merchant=c.merchant AND e.outcome='pending'
                  AND e.effect->>'payment_intent'=c.payment_intent AND d->>'capture'=c.capture_id
                  AND d->>'status' IN ('open','inquiry')
                  AND e.effect->'amount'->>'currency'=c.currency
                  AND (e.effect->'amount'->>'minor_units')::bigint BETWEEN 1 AND c.minor_units
            ), latest AS (
                SELECT DISTINCT ON (dispute_id) status FROM revisions
                ORDER BY dispute_id,provider_time DESC,
                         (status IN ('won','lost','withdrawn','prevented')) DESC,event_id
            )
            SELECT FROM latest WHERE status IN ('open','inquiry')
        )
        FROM stripe_capture_evidence c
        WHERE c.order_id=target_order AND c.merchant=target_merchant
    ), true);
$$;

CREATE INDEX stripe_verified_events_unresolved_intent
    ON stripe_verified_events(environment, merchant, (effect->>'payment_intent'))
    WHERE outcome IN ('pending','review','rejected','illegal_transition');

CREATE OR REPLACE VIEW refundable_coin_purchase_lots AS
SELECT o.id AS order_id, o.payer_account_id, o.environment, i.provider, l.remaining, c.merchant
FROM coin_purchase_orders o
JOIN payment_intents i ON i.id=o.payment_intent_id AND i.account_id=o.payer_account_id
    AND i.amount=o.minor_units AND i.currency=o.currency AND i.state='succeeded'
JOIN wallet_purchase_lots l ON l.purchase_id=o.id AND l.account_id=o.payer_account_id
    AND l.credit_operation_id=i.id
JOIN accounts a ON a.id=o.payer_account_id
LEFT JOIN stripe_capture_evidence c ON i.provider='stripe' AND c.order_id=o.id
    AND c.environment=o.environment AND c.minor_units=i.amount AND c.currency=i.currency
LEFT JOIN stripe_checkouts s ON s.order_id=c.order_id AND s.session_id=i.provider_reference
    AND s.payment_intent=c.payment_intent AND s.captured_at IS NOT NULL
WHERE o.state='paid' AND o.code='COIN_ORDER_PAID' AND NOT o.review_required
  AND a.status='active' AND a.email_verified_at IS NOT NULL AND l.remaining>0
  AND l.remaining::numeric*o.minor_units >= o.coins
  AND (i.provider<>'stripe' OR (
      s.order_id IS NOT NULL AND NOT coin_refund_has_open_stripe_dispute(o.id, c.merchant)
  ))
  -- Match Wallet's check_provider_loss, which fences the entire payer, including
  -- purchases other than the one to which the unresolved evidence belongs.
  AND NOT EXISTS (
      SELECT FROM coin_purchase_orders loss_order
      JOIN stripe_capture_evidence loss_capture ON loss_capture.order_id=loss_order.id
      JOIN stripe_verified_events e ON e.environment=loss_capture.environment AND e.merchant=loss_capture.merchant
      WHERE loss_order.payer_account_id=o.payer_account_id AND loss_order.state='paid'
        AND NOT EXISTS (SELECT FROM bazaar_reversal_waits w WHERE w.order_id=loss_order.id)
        AND e.outcome IN ('pending','review','rejected','illegal_transition')
        AND e.effect->>'payment_intent'=loss_capture.payment_intent
        AND e.effect->'amount'->>'currency'=loss_capture.currency
        AND (e.effect->'amount'->>'minor_units')::bigint > 0
        AND ((e.effect->'action'->'Refund'->>'capture'=loss_capture.capture_id
              AND (e.effect->'amount'->>'minor_units')::bigint <= loss_capture.minor_units
              AND (e.effect->'action'->'Refund'->>'charge_amount')::bigint=loss_capture.minor_units)
          OR (e.effect->'action'->'Dispute'->>'capture'=loss_capture.capture_id
              AND e.effect->'action'->'Dispute'->>'status'='lost'))
  );
