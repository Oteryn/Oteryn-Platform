-- Re-evaluate retained expiry evidence for old creation-key reviews.
UPDATE stripe_verified_events e
SET outcome='pending', retry_at=clock_timestamp()
FROM stripe_checkout_requests r
JOIN stripe_checkouts s USING (order_id)
WHERE e.environment=r.environment AND e.merchant=r.merchant
  AND e.kind='checkout.session.expired' AND e.outcome='review'
  AND r.status='review' AND s.session_id IS NULL
  AND e.effect->'action'->'Checkout'->>'order'=r.order_id::text
  AND e.effect->'amount'->>'currency'=r.currency
  AND (e.effect->'amount'->>'minor_units')::bigint=r.minor_units
  AND EXISTS (
      SELECT FROM audit_log a WHERE a.action='stripe.payment_review' AND a.target=r.order_id::text
        AND a.after->>'reason'='provider_key_expiring'
  );
