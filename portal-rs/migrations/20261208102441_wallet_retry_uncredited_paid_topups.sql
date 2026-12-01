-- The legacy worker collapsed Wallet refusals (including capacity) into one
-- error. Give verified, still-uncredited checkouts one more delivery cycle
-- under the new policy. Keep the original job and idempotency key.
UPDATE outbox j
SET state='pending', attempts=0, run_after=clock_timestamp(), updated_at=clock_timestamp()
FROM payment_intents i
JOIN store_web_topups t ON COALESCE(t.payment_intent_id,t.intended_payment_intent_id)=i.id
    AND t.account_id=i.account_id AND t.minor_units=i.amount AND t.currency=i.currency
JOIN invoices v ON v.intent_id=i.id AND v.account_id=i.account_id
    AND v.amount=i.amount AND v.currency=i.currency
WHERE j.kind='wallet.top_up' AND j.idempotency_key=i.id::text
  AND j.state='dead' AND j.leased_until IS NULL AND j.last_error='top-up wallet refused'
  AND i.state='succeeded' AND t.coins BETWEEN 1 AND 999999999999
  AND j.payload=jsonb_build_object('intent_id',i.id,'account_id',i.account_id,
                                   'amount',i.amount,'currency',i.currency)
  AND EXISTS (SELECT FROM payment_events e
              WHERE e.intent_id=i.id AND e.provider=i.provider AND e.state='succeeded')
  AND NOT EXISTS (SELECT FROM wallet_operations w WHERE w.id=i.id);
