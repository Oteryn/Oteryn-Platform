-- Retry historical wins that could not retire the pre-credit loss while a
-- verified full refund was ignored. The inbox rechecks and applies both events.
UPDATE stripe_verified_events e
SET outcome='pending', retry_at=clock_timestamp()
FROM stripe_dispute_revisions won
JOIN stripe_dispute_revisions lost
  ON lost.environment=won.environment AND lost.merchant=won.merchant
 AND lost.order_id=won.order_id AND lost.payer=won.payer AND lost.dispute_id=won.dispute_id
 AND lost.capture_id=won.capture_id AND lost.currency=won.currency AND lost.minor_units=won.minor_units
 AND lost.status='lost' AND lost.provider_time<won.provider_time
JOIN stripe_verified_events loss_event
  ON loss_event.environment=lost.environment AND loss_event.merchant=lost.merchant
 AND loss_event.event_id=lost.event_id AND loss_event.outcome='applied'
JOIN stripe_capture_evidence c
  ON c.order_id=won.order_id AND c.environment=won.environment AND c.merchant=won.merchant
 AND c.capture_id=won.capture_id AND c.currency=won.currency AND c.minor_units=won.minor_units
JOIN coin_purchase_orders o ON o.id=won.order_id AND o.receipt_id IS NULL
WHERE e.environment=won.environment AND e.merchant=won.merchant AND e.event_id=won.event_id
  AND e.outcome='ignored' AND won.status='won'
  AND e.effect->>'payment_intent'=c.payment_intent AND o.environment=c.environment
  AND ((o.state='processing' AND o.review_required)
    OR (o.state='chargeback' AND o.code='COIN_ORDER_CHARGEBACK_BEFORE_CREDIT'))
  AND EXISTS (
      SELECT FROM coin_purchase_reversals r
      WHERE r.order_id=o.id AND r.provider='stripe' AND r.kind='chargeback'
        AND r.outcome='fenced' AND r.debited=0
        AND r.provider_event_id='stripe:' || encode(sha256(convert_to(format('[%s,%s,%s]',
            to_json(lost.environment), to_json(lost.merchant), to_json(lost.event_id)), 'UTF8')), 'hex')
  )
  AND NOT EXISTS (
      SELECT FROM stripe_dispute_revisions newer
      WHERE newer.environment=won.environment AND newer.merchant=won.merchant
        AND newer.order_id=won.order_id AND newer.dispute_id=won.dispute_id
        AND newer.status='lost' AND newer.provider_time>=won.provider_time
  )
  AND EXISTS (
      SELECT FROM stripe_verified_events refund
      WHERE refund.environment=c.environment AND refund.merchant=c.merchant
        AND refund.kind='charge.refunded' AND refund.outcome='ignored'
        AND refund.effect->>'payment_intent'=c.payment_intent
        AND refund.effect#>>'{amount,currency}'=c.currency
        AND refund.effect#>>'{amount,minor_units}'=c.minor_units::text
        AND refund.effect#>>'{action,Refund,capture}'=c.capture_id
        AND refund.effect#>>'{action,Refund,charge_amount}'=c.minor_units::text
  );
