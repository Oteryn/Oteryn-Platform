-- Expose the Stripe merchant only when the captured checkout matches the lot.
-- Read-only eligibility is scoped by the configured provider, environment and
-- merchant. Booking still rechecks the lot and financial evidence under lock.
CREATE OR REPLACE VIEW refundable_coin_purchase_lots AS
SELECT o.id AS order_id, o.payer_account_id, o.environment, i.provider, l.remaining,
    (SELECT c.merchant
     FROM stripe_capture_evidence c
     JOIN stripe_checkout_requests r ON r.order_id=c.order_id
         AND r.environment=c.environment AND r.merchant=c.merchant
     JOIN stripe_checkouts s ON s.order_id=c.order_id AND s.payment_intent=c.payment_intent
     WHERE i.provider='stripe' AND l.provider=i.provider AND c.order_id=o.id
       AND c.environment=o.environment AND c.capture_id=l.capture_id
       AND c.minor_units=i.amount AND c.currency=i.currency
       AND s.session_id=i.provider_reference AND s.captured_at IS NOT NULL) AS merchant
FROM coin_purchase_orders o
JOIN payment_intents i ON i.id=o.payment_intent_id AND i.account_id=o.payer_account_id
    AND i.amount=o.minor_units AND i.currency=o.currency AND i.state='succeeded'
JOIN wallet_purchase_lots l ON l.purchase_id=o.id AND l.account_id=o.payer_account_id
    AND l.credit_operation_id=i.id
JOIN accounts a ON a.id=o.payer_account_id
WHERE o.state='paid' AND o.code='COIN_ORDER_PAID' AND NOT o.review_required
  AND a.status='active' AND a.email_verified_at IS NOT NULL AND l.remaining>0
  AND l.remaining::numeric*o.minor_units >= o.coins
  AND NOT EXISTS (
      SELECT FROM (
          SELECT DISTINCT ON (d.dispute_id) d.status
          FROM stripe_dispute_revisions d JOIN stripe_capture_evidence c
            ON c.order_id=d.order_id AND c.environment=d.environment
            AND c.merchant=d.merchant AND c.capture_id=d.capture_id
          WHERE d.order_id=o.id
          ORDER BY d.dispute_id,d.provider_time DESC,
              (d.status IN ('won','lost','withdrawn','prevented')) DESC,d.event_id DESC
      ) latest WHERE latest.status IN ('open','inquiry')
  );
