CREATE TABLE wallet_purchase_lots (
    purchase_id uuid PRIMARY KEY,
    account_id uuid NOT NULL REFERENCES wallet_accounts(account_id),
    credit_operation_id uuid NOT NULL UNIQUE REFERENCES wallet_operations(id),
    provider text NOT NULL,
    capture_id text NOT NULL,
    method_code text NOT NULL,
    sandbox boolean NOT NULL,
    purchased_at timestamptz NOT NULL,
    matures_at timestamptz NOT NULL,
    hold_days smallint NOT NULL CHECK (hold_days IN (0, 30, 180)),
    policy_revision text NOT NULL,
    credited bigint NOT NULL CHECK (credited > 0),
    remaining bigint NOT NULL CHECK (remaining BETWEEN 0 AND credited),
    CHECK (matures_at = purchased_at + hold_days * interval '24 hours'),
    UNIQUE (provider, capture_id)
);
CREATE INDEX wallet_purchase_lots_account_maturity
    ON wallet_purchase_lots (account_id, matures_at, purchased_at, purchase_id);
CREATE TRIGGER wallet_purchase_lots_retained BEFORE DELETE OR TRUNCATE
    ON wallet_purchase_lots FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();
CREATE TRIGGER wallet_purchase_lot_evidence_immutable
    BEFORE UPDATE OF purchase_id, account_id, credit_operation_id, provider, capture_id,
        method_code, sandbox, purchased_at, matures_at, hold_days, policy_revision, credited
    ON wallet_purchase_lots FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();

-- A NULL purchase ID records the untracked eligible balance. Source allocations
-- link dispositions to the original debit or reservation, including partial fills.
CREATE TABLE wallet_lot_allocations (
    operation_id uuid NOT NULL REFERENCES wallet_operations(id),
    position bigint NOT NULL CHECK (position > 0),
    purchase_id uuid REFERENCES wallet_purchase_lots(purchase_id),
    coins bigint NOT NULL CHECK (coins > 0),
    was_pending boolean NOT NULL,
    source_operation_id uuid,
    source_position bigint,
    PRIMARY KEY (operation_id, position),
    FOREIGN KEY (source_operation_id, source_position)
        REFERENCES wallet_lot_allocations(operation_id, position) MATCH FULL
);
CREATE INDEX wallet_lot_allocations_source
    ON wallet_lot_allocations (source_operation_id, source_position);
CREATE INDEX wallet_lot_allocations_purchase ON wallet_lot_allocations (purchase_id);
CREATE TRIGGER wallet_lot_allocations_immutable BEFORE UPDATE OR DELETE OR TRUNCATE
    ON wallet_lot_allocations FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();

CREATE TABLE wallet_maturity_receipts (
    operation_id uuid NOT NULL REFERENCES wallet_operations(id),
    account_id uuid NOT NULL REFERENCES wallet_accounts(account_id),
    as_of timestamptz NOT NULL,
    available bigint NOT NULL CHECK (available >= 0),
    pending bigint NOT NULL CHECK (pending BETWEEN 0 AND available),
    reserved bigint NOT NULL CHECK (reserved >= 0),
    PRIMARY KEY (operation_id, account_id)
);
CREATE INDEX wallet_maturity_receipts_account ON wallet_maturity_receipts(account_id);
CREATE TRIGGER wallet_maturity_receipts_immutable BEFORE UPDATE OR DELETE OR TRUNCATE
    ON wallet_maturity_receipts FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();

ALTER TABLE coin_purchase_quotes ADD COLUMN maturity_policy jsonb;
-- Sandbox capture is recorded by the local provider action, never inferred
-- from the time an asynchronous webhook happens to arrive.
ALTER TABLE coin_purchase_orders ADD COLUMN sandbox_captured_at timestamptz;

CREATE INDEX wallet_operations_allocation_refunds ON wallet_operations(reference_id)
    WHERE kind='adjustment' AND reason='allocation-refund';
