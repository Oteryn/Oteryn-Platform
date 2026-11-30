-- Provisioned by Platform before admitting a Game market publisher. The
-- authority/world binding is independent of publisher-supplied evidence.
CREATE TABLE wallet_market_scopes (
    publisher bytea PRIMARY KEY,
    authority text NOT NULL,
    world text NOT NULL,
    generation text COLLATE "C" NOT NULL CHECK (generation ~ '^[0-9]{20}$'),
    UNIQUE (authority, world)
);
CREATE TRIGGER wallet_market_scope_binding_immutable
    BEFORE UPDATE OF publisher, authority, world OR DELETE OR TRUNCATE ON wallet_market_scopes
    FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();

CREATE TABLE wallet_market_checkpoints (
    publisher bytea NOT NULL REFERENCES wallet_market_scopes,
    generation text COLLATE "C" NOT NULL,
    restored_generation text COLLATE "C" NOT NULL CHECK (restored_generation < generation),
    inventory_floor text COLLATE "C" NOT NULL CHECK (inventory_floor <= restored_generation),
    accounts uuid[] NOT NULL,
    game_checkpoint_digest bytea CHECK (octet_length(game_checkpoint_digest)=32),
    PRIMARY KEY (publisher, generation)
);
CREATE TRIGGER wallet_market_checkpoint_binding_immutable
    BEFORE UPDATE OF publisher,generation,restored_generation,inventory_floor,accounts OR DELETE OR TRUNCATE
    ON wallet_market_checkpoints FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();
CREATE TRIGGER wallet_market_checkpoint_completed_immutable
    BEFORE UPDATE OF game_checkpoint_digest ON wallet_market_checkpoints FOR EACH ROW
    WHEN (OLD.game_checkpoint_digest IS NOT NULL) EXECUTE FUNCTION wallet_reject_rewrite();
CREATE TABLE wallet_market_fences (
    publisher bytea NOT NULL,
    generation text COLLATE "C" NOT NULL,
    account_id uuid NOT NULL REFERENCES wallet_accounts,
    PRIMARY KEY (publisher, generation, account_id),
    FOREIGN KEY (publisher, generation) REFERENCES wallet_market_checkpoints
);
CREATE INDEX wallet_market_fences_account ON wallet_market_fences(account_id);

-- The parent reservation is declared before it is committed. Wallet marks
-- the exact admission committed alongside the ordinary v2 reserve receipt.
CREATE TABLE wallet_market_take_admissions (
    parent_take_id uuid PRIMARY KEY,
    publisher bytea NOT NULL REFERENCES wallet_market_scopes,
    generation text COLLATE "C" NOT NULL,
    offer_id uuid NOT NULL,
    seller uuid NOT NULL,
    coins bigint NOT NULL CHECK (coins > 0),
    price bigint NOT NULL CHECK (price > 0),
    reservation_id uuid UNIQUE REFERENCES wallet_coin_wire_operations,
    CHECK (reservation_id IS NULL OR reservation_id=parent_take_id),
    CHECK (offer_id <> parent_take_id)
);
CREATE TRIGGER wallet_market_take_admission_binding_immutable
    BEFORE UPDATE OF parent_take_id,publisher,generation,offer_id,seller,coins,price
    OR DELETE OR TRUNCATE ON wallet_market_take_admissions
    FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();

-- Settlement and restore share this key even when no Wallet operation exists.
CREATE TABLE wallet_market_operation_keys (operation_id uuid PRIMARY KEY);

CREATE TABLE wallet_market_inventory (
    operation_id uuid PRIMARY KEY REFERENCES wallet_market_operation_keys,
    inventory_sequence bigint GENERATED ALWAYS AS IDENTITY UNIQUE,
    publisher bytea NOT NULL REFERENCES wallet_market_scopes,
    generation text COLLATE "C" NOT NULL,
    discovered_generation text COLLATE "C" NOT NULL CHECK (discovered_generation >= generation),
    seller uuid NOT NULL,
    buyer uuid NOT NULL,
    reservation_id uuid NOT NULL,
    parent_take_id uuid UNIQUE,
    coins bigint NOT NULL CHECK (coins > 0),
    intent bytea NOT NULL,
    intent_digest bytea GENERATED ALWAYS AS (sha256(intent)) STORED
);
CREATE INDEX wallet_market_inventory_page ON wallet_market_inventory(publisher, inventory_sequence);
CREATE INDEX wallet_market_inventory_seller ON wallet_market_inventory(seller);
CREATE INDEX wallet_market_inventory_buyer ON wallet_market_inventory(buyer);
CREATE TRIGGER wallet_market_inventory_immutable
    BEFORE UPDATE OR DELETE OR TRUNCATE ON wallet_market_inventory
    FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();

CREATE TABLE wallet_market_commits (
    operation_id uuid PRIMARY KEY REFERENCES wallet_market_inventory,
    FOREIGN KEY (operation_id) REFERENCES wallet_coin_wire_operations,
    receipt_digest bytea NOT NULL CHECK (octet_length(receipt_digest)=32)
);
CREATE TABLE wallet_market_dispositions (
    operation_id uuid PRIMARY KEY REFERENCES wallet_market_inventory,
    kind text NOT NULL CHECK (kind IN ('no_settlement', 'reversed')),
    receipt bytea NOT NULL,
    release_operation_id uuid UNIQUE REFERENCES wallet_operations,
    release_receipt bytea,
    reversal_operation_id uuid UNIQUE REFERENCES wallet_operations,
    CHECK ((release_receipt IS NULL) = (release_operation_id IS NULL)),
    CHECK ((kind='reversed') = (reversal_operation_id IS NOT NULL)),
    CHECK (kind='no_settlement' OR release_operation_id IS NULL)
);
CREATE TABLE wallet_market_gold_evidence (
    operation_id uuid NOT NULL REFERENCES wallet_market_inventory,
    generation text COLLATE "C" NOT NULL,
    kind text NOT NULL CHECK (kind IN ('gold_absent', 'terminal')),
    evidence bytea NOT NULL,
    PRIMARY KEY (operation_id, generation, kind)
);
CREATE TRIGGER wallet_market_commits_immutable
    BEFORE UPDATE OR DELETE OR TRUNCATE ON wallet_market_commits
    FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();
CREATE TRIGGER wallet_market_dispositions_immutable
    BEFORE UPDATE OR DELETE OR TRUNCATE ON wallet_market_dispositions
    FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();
CREATE TRIGGER wallet_market_gold_evidence_immutable
    BEFORE UPDATE OR DELETE OR TRUNCATE ON wallet_market_gold_evidence
    FOR EACH STATEMENT EXECUTE FUNCTION wallet_reject_rewrite();

ALTER TABLE wallet_operations DROP CONSTRAINT wallet_operations_kind_check;
ALTER TABLE wallet_operations ADD CONSTRAINT wallet_operations_kind_check CHECK
    (kind IN ('transfer','adjustment','reserve','release','capture','store_purchase','top_up',
              'reward','staff_grant','settlement','debt_settlement','pass_purchase',
              'card_set_purchase','transfer_reversal','market_reversal'));
CREATE INDEX wallet_market_reversal_source ON wallet_operations(reference_id)
    WHERE kind='market_reversal' AND reason='restore-reservation';
