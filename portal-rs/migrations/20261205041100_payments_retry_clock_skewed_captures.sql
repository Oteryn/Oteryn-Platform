-- Give captures rejected solely for small clock differences one recovery pass.
-- The worker still verifies the complete merchant, order and capture binding.
UPDATE stripe_verified_events AS event
SET outcome = 'pending', retry_at = clock_timestamp()
WHERE event.outcome = 'rejected'
  AND event.kind IN ('charge.succeeded', 'charge.captured')
  AND EXISTS (
      SELECT FROM audit_log AS review
      WHERE review.action = 'stripe.payment_review'
        AND review.target = event.event_id
        AND review.after->>'environment' = event.environment
        AND review.after->>'merchant' = event.merchant
        AND review.after->>'type' = event.kind
        AND review.after->>'reason' = 'capture_time_in_future'
        AND CASE WHEN jsonb_typeof(event.effect#>'{action,Capture,timestamp}') = 'number'
                 THEN (event.effect#>>'{action,Capture,timestamp}')::numeric END
            BETWEEN extract(epoch FROM review.created_at)
                AND extract(epoch FROM review.created_at) + 5
  );
