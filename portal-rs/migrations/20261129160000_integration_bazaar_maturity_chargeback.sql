-- Existing auctions retain their original funding obligations.
ALTER TABLE bazaar_listings ADD COLUMN mature_coin_funding boolean NOT NULL DEFAULT false,
    ADD CHECK (NOT mature_coin_funding OR currency='coins');

CREATE TABLE wallet_bazaar_reserve_sources (
    operation_id uuid PRIMARY KEY REFERENCES wallet_operations(id),
    reservation uuid NOT NULL,
    account_id uuid NOT NULL REFERENCES wallet_accounts(account_id),
    funding_order bigint GENERATED ALWAYS AS IDENTITY
);
CREATE INDEX wallet_bazaar_reserve_sources_hold
    ON wallet_bazaar_reserve_sources(reservation, account_id, funding_order);
CREATE INDEX wallet_bazaar_reserve_sources_account ON wallet_bazaar_reserve_sources(account_id);
CREATE TRIGGER wallet_bazaar_reserve_sources_immutable BEFORE UPDATE OR DELETE OR TRUNCATE
    ON wallet_bazaar_reserve_sources FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();

-- Directly purchased tranches retain an immutable link to the original
-- purchase. Inherited coins spent again are final value for the next seller.
CREATE TABLE wallet_bazaar_sale_allocations (
    id uuid PRIMARY KEY,
    sale_id uuid NOT NULL REFERENCES bazaar_settlements(id),
    capture_operation_id uuid NOT NULL,
    position bigint NOT NULL,
    purchase_id uuid REFERENCES wallet_purchase_lots(purchase_id),
    seller_lot_id uuid UNIQUE REFERENCES wallet_purchase_lots(purchase_id),
    gross_before bigint NOT NULL CHECK (gross_before >= 0),
    gross bigint NOT NULL CHECK (gross > 0),
    net bigint NOT NULL CHECK (net BETWEEN 0 AND gross),
    commission bigint GENERATED ALWAYS AS (gross-net) STORED,
    CHECK (seller_lot_id IS NULL OR purchase_id IS NOT NULL),
    FOREIGN KEY (capture_operation_id, position) REFERENCES wallet_lot_allocations(operation_id, position),
    UNIQUE (sale_id, position)
);
CREATE INDEX wallet_bazaar_sale_allocations_capture
    ON wallet_bazaar_sale_allocations(capture_operation_id, position);
CREATE INDEX wallet_bazaar_sale_allocations_purchase
    ON wallet_bazaar_sale_allocations(purchase_id, sale_id, position);
CREATE TRIGGER wallet_bazaar_sale_allocations_immutable BEFORE UPDATE OR DELETE OR TRUNCATE
    ON wallet_bazaar_sale_allocations FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();

-- The order record still fences the original payer and captures the cumulative
-- gross reversal. Seller debt is by allocation, with its own debtor and key.
ALTER TABLE coin_purchase_reversals DROP CONSTRAINT coin_purchase_reversals_check,
    DROP CONSTRAINT coin_purchase_reversals_check1,
    ADD COLUMN bazaar_allocated bigint NOT NULL DEFAULT 0,
    ADD CHECK (bazaar_allocated BETWEEN 0 AND coins),
    ADD CHECK (debited BETWEEN 0 AND coins - bazaar_allocated),
    ADD CHECK (outcome <> 'debited' OR debited + bazaar_allocated = coins),
    ADD CHECK (outcome <> 'fenced' OR (debited = 0 AND bazaar_allocated = 0));

CREATE TABLE bazaar_chargeback_allocations (
    id uuid PRIMARY KEY,
    reversal_id uuid NOT NULL REFERENCES coin_purchase_reversals(id) DEFERRABLE INITIALLY DEFERRED,
    sale_allocation_id uuid NOT NULL REFERENCES wallet_bazaar_sale_allocations(id),
    seller uuid NOT NULL REFERENCES wallet_accounts(account_id),
    gross bigint NOT NULL CHECK (gross > 0),
    net bigint NOT NULL CHECK (net BETWEEN 0 AND gross),
    commission bigint NOT NULL CHECK (commission = gross - net),
    debited bigint NOT NULL CHECK (debited BETWEEN 0 AND net),
    debit_operation_id uuid UNIQUE REFERENCES wallet_operations(id),
    CHECK ((debit_operation_id IS NOT NULL) = (debited > 0)),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    UNIQUE (sale_allocation_id, reversal_id)
);
CREATE INDEX bazaar_chargeback_allocations_seller ON bazaar_chargeback_allocations(seller, created_at);
CREATE INDEX bazaar_chargeback_allocations_reversal ON bazaar_chargeback_allocations(reversal_id);
CREATE TRIGGER bazaar_chargeback_allocations_immutable BEFORE UPDATE OR DELETE OR TRUNCATE
    ON bazaar_chargeback_allocations FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();

CREATE OR REPLACE VIEW coin_outstanding_debts AS
    SELECT r.id AS reversal_id, r.order_id, r.payer_account_id AS account_id, r.created_at,
           r.coins - r.debited - r.bazaar_allocated - COALESCE(
               (SELECT SUM(s.coins) FROM coin_debt_settlements s WHERE s.reversal_id = r.id), 0
           )::bigint AS owed
    FROM coin_purchase_reversals r WHERE r.outcome = 'held'
    UNION ALL
    SELECT r.debt_id, NULL::uuid, o.counterparty_id, r.created_at,
           o.amount - r.debited - COALESCE(
               (SELECT SUM(s.coins) FROM coin_debt_settlements s WHERE s.reversal_id = r.debt_id), 0
           )::bigint
    FROM wallet_operations o JOIN wallet_transfer_reversals r ON r.id = o.id
    WHERE o.kind = 'transfer_reversal' AND r.debited < o.amount
    UNION ALL
    SELECT a.id, NULL::uuid, a.seller, a.created_at,
           a.net - a.debited - COALESCE(
               (SELECT SUM(s.coins) FROM coin_debt_settlements s WHERE s.reversal_id = a.id), 0
           )::bigint
    FROM bazaar_chargeback_allocations a WHERE a.net > a.debited;

-- A verified reversal may have to wait for an executable Game handoff to
-- resolve. Keep the original event retryable and fence unrelated handoffs.
CREATE TABLE bazaar_reversal_waits (
    order_id uuid NOT NULL REFERENCES coin_purchase_orders(id),
    provider_event_id text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (order_id, provider_event_id)
);
CREATE TABLE bazaar_funding_reversals (
    listing_id uuid PRIMARY KEY REFERENCES bazaar_listings(id),
    order_id uuid NOT NULL REFERENCES coin_purchase_orders(id)
);
CREATE INDEX bazaar_funding_reversals_order ON bazaar_funding_reversals(order_id);

CREATE VIEW bazaar_live_funding AS
    SELECT DISTINCT h.id AS listing_id,h.account_id,a.purchase_id
    FROM wallet_lot_allocations a
    JOIN wallet_bazaar_reserve_sources r USING(operation_id)
    JOIN bazaar_coin_holds h ON (h.id,h.account_id)=(r.reservation,r.account_id)
    WHERE h.amount>0 AND NOT h.completed AND a.purchase_id IS NOT NULL
      AND a.coins > COALESCE((SELECT sum(d.coins) FROM wallet_lot_allocations d
          WHERE (d.source_operation_id,d.source_position)=(a.operation_id,a.position)),0);

-- These failures never enter the house-forfeit disposition. The original
-- reserve is returned before the separate character-custody return.
CREATE TABLE bazaar_auction_funding_failures (
    listing_id uuid PRIMARY KEY REFERENCES bazaar_listings(id),
    buyer uuid NOT NULL,
    reservation uuid NOT NULL,
    reason text NOT NULL CHECK (reason IN (
        'seller_unavailable','seller_capacity','escrow_unavailable','window_unavailable'
    )),
    deadline timestamptz NOT NULL,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp()
);
CREATE TRIGGER bazaar_auction_funding_failures_immutable BEFORE UPDATE OR DELETE OR TRUNCATE
    ON bazaar_auction_funding_failures FOR EACH STATEMENT EXECUTE FUNCTION bazaar_append_only();

ALTER TABLE bazaar_authority_browser_requests
    DROP CONSTRAINT bazaar_authority_browser_requests_action_check,
    ADD COLUMN payment_reservation uuid,
    ADD COLUMN payment_price bigint,
    ADD COLUMN payment_deadline timestamptz,
    ADD CHECK (
        (action IN ('resume','cancel') AND payment_reservation IS NULL AND payment_price IS NULL AND payment_deadline IS NULL)
        OR (action='pay' AND payment_reservation IS NOT NULL AND payment_price>0
            AND payment_price IS NOT NULL AND payment_deadline IS NOT NULL)
    );

CREATE TABLE bazaar_deposit_refunds (
    listing_id uuid PRIMARY KEY REFERENCES bazaar_listings(id),
    operation_id uuid NOT NULL UNIQUE REFERENCES wallet_operations(id) DEFERRABLE INITIALLY DEFERRED
);
CREATE TRIGGER bazaar_deposit_refunds_immutable BEFORE UPDATE OR DELETE OR TRUNCATE
    ON bazaar_deposit_refunds FOR EACH STATEMENT EXECUTE FUNCTION bazaar_append_only();
CREATE INDEX wallet_operations_bazaar_deposit_refunds ON wallet_operations(reference_id)
    WHERE reason='bazaar-listing-deposit-refund';
