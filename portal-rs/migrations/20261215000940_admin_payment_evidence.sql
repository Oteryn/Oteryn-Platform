-- Index the append-only retry receipts, including accepted retries from older releases.
CREATE INDEX audit_wallet_topup_requeue_receipts
    ON audit_log (actor, target) WHERE action = 'wallet.top_up.requeued';

-- Merchant-qualified event IDs are also searchable without first knowing the merchant.
CREATE INDEX stripe_verified_events_by_event_id ON stripe_verified_events (event_id);
