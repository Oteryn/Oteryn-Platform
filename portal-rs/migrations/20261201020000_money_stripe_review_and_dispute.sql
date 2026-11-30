ALTER TABLE stripe_dispute_revisions DROP CONSTRAINT stripe_dispute_revisions_status_check;
ALTER TABLE stripe_dispute_revisions ADD CONSTRAINT stripe_dispute_revisions_status_check
    CHECK (status IN ('open','inquiry','won','lost','withdrawn','prevented'));

-- A review could overwrite a completed bind. Restore it only where the
-- existing session and intent still match the original checkout request.
UPDATE stripe_checkout_requests r SET status='bound'
FROM stripe_checkouts s, coin_purchase_orders o, payment_intents i
WHERE r.status='review' AND r.order_id=s.order_id AND r.order_id=o.id
  AND r.environment=o.environment AND r.request_key=o.payment_intent_id
  AND i.id=r.request_key AND i.provider='stripe' AND i.provider_reference=s.session_id
  AND i.account_id=o.payer_account_id AND i.amount=r.minor_units AND i.currency=r.currency
  AND o.minor_units=r.minor_units AND o.currency=r.currency AND s.checkout_url IS NOT NULL;

-- Pending sessions in review have no customer action. Surface the review
-- through the order state so these orders cannot advertise a checkout link.
UPDATE coin_purchase_orders o SET state='processing',review_required=true,checkout_url=NULL,
    code='COIN_ORDER_REVIEW_REQUIRED',revision=revision+1,updated_at=now()
FROM stripe_checkout_requests r
WHERE r.order_id=o.id AND r.status='review' AND o.state='awaiting_payment';
