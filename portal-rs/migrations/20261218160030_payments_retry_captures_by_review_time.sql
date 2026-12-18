-- The earlier backfill used audit_log.created_at, which records transaction
-- start. The audit row's database-generated UUIDv7 records insertion just
-- after the capture clock check and is the closest historical time available.
-- Requeue only the missed interval. The worker still checks the full binding.
UPDATE stripe_verified_events AS event
SET outcome = 'pending', retry_at = clock_timestamp()
WHERE event.outcome = 'rejected'
  AND event.kind IN ('charge.succeeded', 'charge.captured')
  AND EXISTS (
      SELECT FROM audit_log AS review
      CROSS JOIN LATERAL (
          SELECT CASE WHEN jsonb_typeof(event.effect#>'{action,Capture,timestamp}') = 'number'
                      THEN (event.effect#>>'{action,Capture,timestamp}')::numeric END AS epoch
      ) AS capture
      WHERE review.action = 'stripe.payment_review'
        AND review.target = event.event_id
        AND review.after->>'environment' = event.environment
        AND review.after->>'merchant' = event.merchant
        AND review.after->>'type' = event.kind
        AND review.after->>'reason' = 'capture_time_in_future'
        AND uuid_extract_version(review.id) = 7
        AND capture.epoch > extract(epoch FROM review.created_at) + 5
        AND capture.epoch BETWEEN extract(epoch FROM uuid_extract_timestamp(review.id))
                              AND extract(epoch FROM uuid_extract_timestamp(review.id)) + 5
  );
