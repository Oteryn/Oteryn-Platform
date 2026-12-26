-- Only the sandbox has this funding method. Use the agreed order price
-- and the browser reservation, never the current catalogue.
CREATE VIEW sandbox_payment_lines AS
SELECT p.id AS intent_id, p.account_id, coalesce(o.id,t.operation_id) AS order_id,
       coalesce(o.coins,t.coins) AS coins, o.exponent
FROM payment_intents p
LEFT JOIN coin_purchase_orders o ON o.payment_intent_id=p.id
    AND o.payer_account_id=p.account_id AND o.minor_units=p.amount AND o.currency=p.currency
LEFT JOIN LATERAL (
    SELECT operation_id, coins FROM store_web_topups
    WHERE o.id IS NULL AND account_id=p.account_id AND minor_units=p.amount AND currency=p.currency
      AND (payment_intent_id=p.id OR (payment_intent_id IS NULL AND intended_payment_intent_id=p.id))
      AND (intended_payment_intent_id IS NULL OR intended_payment_intent_id=p.id)
    ORDER BY payment_intent_id NULLS LAST, operation_id LIMIT 1
) t ON true
WHERE p.provider='test';

-- These copies of existing export fields follow the invoice retention cycle.
ALTER TABLE invoices ADD COLUMN line_version smallint,
    ADD COLUMN line_order uuid, ADD COLUMN line_coins bigint, ADD COLUMN line_exponent smallint;

CREATE INDEX payment_exception_events ON payment_provider_webhook_events(received_at DESC,event_id DESC)
    WHERE outcome IN ('unknown_order','rejected','illegal_transition');
CREATE INDEX sandbox_payment_results ON payment_intents(state,updated_at,id) WHERE provider='test';

-- Retention can still anonymize the billed account and dispose of the row.
CREATE FUNCTION preserve_sandbox_receipt() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'Issued receipt facts are final' USING ERRCODE = '23514';
END;
$$;
CREATE TRIGGER preserve_sandbox_receipt
BEFORE UPDATE OF id,intent_id,amount,currency,created_at,line_version,line_order,line_coins,line_exponent
ON invoices FOR EACH ROW WHEN (OLD.line_version = 1)
EXECUTE FUNCTION preserve_sandbox_receipt();
