-- The prior lot credit is still fixed by its immutable top-up. A Stripe
-- reinstatement may add to that credit only with recorded withheld principal.
ALTER TABLE stripe_dispute_reinstatements
    ADD COLUMN withheld_coins bigint NOT NULL DEFAULT 0
        CHECK (withheld_coins BETWEEN 0 AND coins);

CREATE FUNCTION wallet_check_reinstated_lot_credit() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF OLD.provider <> 'stripe' OR NEW.credited <= OLD.credited
       OR NEW.credited IS DISTINCT FROM (
           SELECT o.amount + COALESCE((
               SELECT sum(r.withheld_coins) FROM stripe_dispute_reinstatements r
               WHERE r.order_id=OLD.purchase_id
           ),0)
           FROM wallet_operations o
           WHERE o.id=OLD.credit_operation_id AND o.account_id=OLD.account_id AND o.kind='top_up'
       ) THEN
        RAISE EXCEPTION 'wallet lot credit requires recorded Stripe reinstatement' USING ERRCODE = '55000';
    END IF;
    RETURN NEW;
END;
$$;

CREATE OR REPLACE TRIGGER wallet_purchase_lot_evidence_immutable
    BEFORE UPDATE OF purchase_id, account_id, credit_operation_id, provider, capture_id,
        method_code, sandbox, purchased_at, matures_at, hold_days, policy_revision
    ON wallet_purchase_lots FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();

CREATE TRIGGER wallet_purchase_lot_credit_evidence
    BEFORE UPDATE OF credited ON wallet_purchase_lots
    FOR EACH ROW EXECUTE FUNCTION wallet_check_reinstated_lot_credit();
