-- Account-trust checks look up unresolved disputes by merchant-scoped intent,
-- including review rows outside the existing pending intent index.
CREATE INDEX stripe_verified_events_unresolved_dispute_intent
    ON stripe_verified_events(environment, merchant, (effect->>'payment_intent'))
    WHERE outcome IN ('pending', 'review') AND effect->'action' ? 'Dispute';
