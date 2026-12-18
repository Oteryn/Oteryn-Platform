-- Local activity in the window plus all bindings named by the provider.
-- Reversal totals are cumulative, including movements outside the window.
WITH captures AS NOT MATERIALIZED (
    SELECT c.order_id, c.capture_id, c.payment_intent, c.captured_at, o.minor_units, o.currency
    FROM stripe_capture_evidence c JOIN coin_purchase_orders o ON o.id = c.order_id
    WHERE c.environment = $1 AND c.merchant = $2 AND o.environment = $1
), refund_orders AS (
    SELECT order_id FROM coin_capture_reversals
    WHERE phase = 'refund' AND created_at >= $3 AND created_at < $4
    UNION
    SELECT order_id FROM coin_purchase_reversals
    WHERE kind = 'refund' AND provider = 'stripe' AND created_at >= $3 AND created_at < $4
    UNION
    SELECT c.order_id FROM audit_log a JOIN captures c ON a.target = c.order_id::text
    WHERE a.action = 'coin_purchase.refund_dispatched' AND a.created_at >= $3 AND a.created_at < $4
    UNION
    SELECT order_id FROM captures WHERE capture_id = ANY($6)
), refund_totals AS (
    -- The order-level recovery flag describes the combined Wallet loss.
    -- Use it only for historical whole refunds without principal evidence.
    SELECT c.capture_id, c.currency, c.order_id, COALESCE(
        GREATEST(
            (SELECT max(r.minor_units) FROM coin_capture_reversals r
             WHERE r.order_id = c.order_id AND r.phase = 'refund'),
            (SELECT max((a.after->'amount'->>'minor_units')::bigint
                         + COALESCE((a.after->>'prior_capture_refunded_minor')::bigint, 0))
             FROM audit_log a JOIN wallet_operations w ON w.id = a.request_id
             WHERE w.reference_id = c.order_id AND w.reason = 'coin-purchase-refund'
               AND a.target = c.order_id::text AND NOT (a.after @> '{"pre_credit":true}'::jsonb)
               AND a.action = 'coin_purchase.refund_dispatched')
        ),
        (SELECT c.minor_units FROM coin_purchase_reversals r
         WHERE r.order_id = c.order_id AND r.kind = 'refund'
           AND r.provider = 'stripe' AND NOT r.partial)
    ) AS amount
    FROM refund_orders r JOIN captures c USING (order_id)
), dispute_candidates AS (
    SELECT dispute_id FROM stripe_dispute_revisions
    WHERE environment = $1 AND merchant = $2 AND provider_time >= $3 AND provider_time < $4
    UNION
    SELECT unnest($7::text[])
), disputes AS (
    SELECT d.* FROM dispute_candidates keys CROSS JOIN LATERAL (
        SELECT dispute_id, order_id, minor_units, currency, capture_id, status
        FROM stripe_dispute_revisions
        WHERE environment = $1 AND merchant = $2 AND dispute_id = keys.dispute_id
        ORDER BY provider_time DESC,
                 (status IN ('won','lost','withdrawn','prevented')) DESC, event_id DESC LIMIT 1
    ) d
), facts AS (
SELECT 'charge' AS kind, capture_id AS reference, minor_units AS amount, currency,
       payment_intent AS binding, NULL::text AS status, order_id, NULL::bigint AS reversal_amount
FROM captures WHERE (captured_at >= $3 AND captured_at < $4) OR capture_id = ANY($5)
UNION ALL
SELECT 'refund', capture_id, amount, currency, NULL, NULL, order_id, NULL
FROM refund_totals WHERE amount > 0
UNION ALL
SELECT 'dispute', d.dispute_id, d.minor_units, d.currency, d.capture_id, d.status, d.order_id,
       CASE WHEN d.status = 'lost' THEN COALESCE(
           (SELECT max(r.minor_units) FROM coin_capture_reversals r
            WHERE r.order_id = d.order_id AND r.dispute_id = d.dispute_id AND r.phase = 'lost'),
           (SELECT c.minor_units FROM coin_purchase_reversals r JOIN captures c USING (order_id)
            WHERE r.order_id = d.order_id AND r.kind = 'chargeback'
              AND r.provider = 'stripe' AND NOT r.partial
              AND NOT EXISTS (SELECT FROM coin_capture_reversals detailed
                              WHERE detailed.order_id = d.order_id AND detailed.phase = 'lost'))
       ) END
FROM disputes d
)
SELECT * FROM facts
WHERE $9::text IS NULL OR (kind COLLATE "C", reference COLLATE "C") > ($9, $10 COLLATE "C")
ORDER BY kind COLLATE "C", reference COLLATE "C"
LIMIT $8
