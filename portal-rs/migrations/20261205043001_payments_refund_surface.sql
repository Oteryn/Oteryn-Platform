-- Read-only eligibility for the account history and checkout form. Booking
-- rechecks the exact lot under lock before debiting it.
CREATE VIEW refundable_coin_purchase_lots AS
SELECT o.id AS order_id, o.payer_account_id, o.environment, i.provider, l.remaining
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
