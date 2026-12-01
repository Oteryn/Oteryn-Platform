-- The intent-keyed job and the historical refund-refusal retry can coexist.
-- Only jobs bound to the immutable checkout terms count as delivery evidence.
CREATE FUNCTION browser_topup_delivery(intent uuid, payer uuid, amount_minor bigint, currency_code text)
RETURNS TABLE (
    linked boolean, job_id uuid, state text, stored_state text, attempts integer,
    max_attempts integer, leased_until timestamptz, updated_at timestamptz
)
LANGUAGE sql STABLE AS $$
    SELECT checkout.payment_intent_id IS NOT NULL, delivery.id, delivery.delivery_state,
           delivery.state, delivery.attempts, delivery.max_attempts,
           delivery.leased_until, delivery.updated_at
    FROM (
        SELECT t.payment_intent_id
        FROM store_web_topups t
        WHERE (t.payment_intent_id=intent OR
               (t.payment_intent_id IS NULL AND t.intended_payment_intent_id=intent))
          AND t.account_id=payer AND t.minor_units=amount_minor
          AND t.currency=currency_code
        ORDER BY t.payment_intent_id NULLS LAST
        LIMIT 1
    ) checkout
    LEFT JOIN commerce_refunds refund ON refund.intent_id=intent AND refund.account_id=payer
    CROSS JOIN LATERAL (
        SELECT jobs.* FROM (
            SELECT j.*, CASE WHEN j.state='running' AND j.attempts>=j.max_attempts
                                  AND j.leased_until<=statement_timestamp()
                             THEN 'dead' ELSE j.state END AS delivery_state
            FROM outbox j
            WHERE j.kind='wallet.top_up'
              AND j.idempotency_key IN (intent::text, 'refund-refused:' || refund.operation_id::text)
              AND j.payload=jsonb_build_object('intent_id',intent,'account_id',payer,
                                               'amount',amount_minor,'currency',currency_code)
        ) jobs
        ORDER BY CASE delivery_state WHEN 'dead' THEN 2 WHEN 'done' THEN 1 ELSE 0 END,
                 (jobs.idempotency_key=intent::text) DESC
        LIMIT 1
    ) delivery
$$;

CREATE INDEX outbox_browser_topup_review_queue ON outbox ((payload->>'intent_id'))
    WHERE kind='wallet.top_up'
      AND (state='dead' OR (state='running' AND attempts>=max_attempts));
