ALTER TABLE character_commands DROP CONSTRAINT character_commands_command_check;
ALTER TABLE character_commands ADD CONSTRAINT character_commands_command_check CHECK
    (command IN ('CreateCharacter', 'TransferCharacterOwnership', 'ScheduleCharacterDeletion',
                 'CancelCharacterDeletion', 'RenameCharacter', 'TransferCharacterWorld', 'ChangeCharacterSex'));

ALTER TABLE world_status ADD COLUMN world_transfer_eligible boolean NOT NULL DEFAULT false;

CREATE TABLE character_placement_requests (
    operation_id uuid PRIMARY KEY,
    account_id uuid NOT NULL REFERENCES accounts(id),
    request_id uuid NOT NULL,
    character_id uuid NOT NULL,
    source_world_id uuid NOT NULL,
    destination_world_id uuid,
    requested_sex smallint,
    expected_character_revision numeric(20,0) NOT NULL
        CHECK (expected_character_revision BETWEEN 1 AND 18446744073709551615),
    policy_revision numeric(20,0) NOT NULL CHECK (policy_revision BETWEEN 1 AND 18446744073709551615),
    expires_at numeric(20,0) NOT NULL CHECK (expires_at BETWEEN 1 AND 18446744073709551615),
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (account_id, request_id),
    UNIQUE (operation_id, character_id),
    CHECK (num_nonnulls(destination_world_id, requested_sex) = 1),
    CHECK (destination_world_id <> source_world_id),
    CHECK (requested_sex IN (1, 2))
);

CREATE TABLE character_placement_orders (
    operation_id uuid PRIMARY KEY,
    character_id uuid NOT NULL,
    FOREIGN KEY (operation_id, character_id)
        REFERENCES character_placement_requests(operation_id, character_id),
    reservation_id uuid UNIQUE REFERENCES wallet_reservations(id),
    reserve_key text UNIQUE GENERATED ALWAYS AS
        (CASE WHEN reservation_id IS NOT NULL THEN 'world-transfer:reserve:' || operation_id::text END) STORED,
    capture_id uuid UNIQUE,
    capture_key text UNIQUE GENERATED ALWAYS AS
        (CASE WHEN capture_id IS NOT NULL THEN 'world-transfer:capture:' || operation_id::text END) STORED,
    release_id uuid UNIQUE,
    release_key text UNIQUE GENERATED ALWAYS AS
        (CASE WHEN release_id IS NOT NULL THEN 'world-transfer:release:' || operation_id::text END) STORED,
    compensate_id uuid UNIQUE,
    compensate_key text UNIQUE GENERATED ALWAYS AS
        (CASE WHEN compensate_id IS NOT NULL THEN 'world-transfer:compensate:' || operation_id::text END) STORED,
    amount bigint,
    state text NOT NULL DEFAULT 'PENDING'
        CHECK (state IN ('PENDING', 'RECONCILE', 'COMMITTED', 'REFUSED', 'COMPENSATED')),
    character_revision numeric(20,0)
        CHECK (character_revision BETWEEN 1 AND 18446744073709551615),
    refusal_code text CHECK (refusal_code ~ '^CHAR_CMD_[A-Z0-9_]{1,64}$'),
    fenced boolean NOT NULL DEFAULT true,
    CHECK ((reservation_id IS NULL AND capture_id IS NULL AND release_id IS NULL AND compensate_id IS NULL AND amount IS NULL)
        OR (num_nonnulls(reservation_id, capture_id, release_id, compensate_id, amount) = 5 AND amount = 750
            AND reservation_id <> capture_id AND reservation_id <> release_id AND capture_id <> release_id
            AND compensate_id NOT IN (reservation_id, capture_id, release_id))),
    CHECK (state <> 'COMPENSATED' OR reservation_id IS NOT NULL),
    CHECK ((state IN ('COMMITTED', 'COMPENSATED')) = (character_revision IS NOT NULL)),
    CHECK ((state IN ('REFUSED', 'COMPENSATED')) = (refusal_code IS NOT NULL)),
    CHECK (fenced OR state IN ('COMMITTED', 'REFUSED', 'COMPENSATED'))
);

CREATE INDEX character_placement_fenced
    ON character_placement_orders(character_id) WHERE fenced;
CREATE INDEX character_placement_committed_revision
    ON character_placement_orders(character_id, character_revision) WHERE state = 'COMMITTED';
CREATE INDEX character_placement_reconcile
    ON character_placement_orders(operation_id) WHERE state = 'RECONCILE';

-- Existing publishers share this lock with new request admission. Block legacy
-- publication while the character has a durable service fence.
CREATE FUNCTION check_character_placement_fence() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE subject uuid;
BEGIN
    IF TG_TABLE_NAME = 'character_commands' THEN
        subject := (NEW.binding_json::jsonb->>'character_id')::uuid;
    ELSE
        SELECT a.asset_id INTO subject FROM bazaar_authority_assets a
            JOIN bazaar_listings l ON l.id = a.listing_id
            WHERE l.id = NEW.listing_id AND l.kind = 'character';
    END IF;
    IF subject IS NOT NULL THEN
        PERFORM pg_advisory_xact_lock(22005160000);
        IF EXISTS (SELECT 1 FROM character_placement_orders o
                   LEFT JOIN character_commands c ON c.id = o.operation_id
                   WHERE o.character_id = subject AND (o.fenced OR c.state = 'PENDING')) THEN
            RAISE EXCEPTION 'character service fence is active' USING ERRCODE = '23514';
        END IF;
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER character_commands_placement_fence
BEFORE INSERT ON character_commands
FOR EACH ROW EXECUTE FUNCTION check_character_placement_fence();

CREATE TRIGGER bazaar_game_outbox_placement_fence
BEFORE INSERT ON bazaar_game_outbox
FOR EACH ROW WHEN (NEW.command IN ('LockBazaarCharacter', 'BindBazaarCharacterTransfer'))
EXECUTE FUNCTION check_character_placement_fence();

CREATE TRIGGER bazaar_transfer_placement_fence
BEFORE INSERT ON bazaar_authority_transfers
FOR EACH ROW EXECUTE FUNCTION check_character_placement_fence();

CREATE TRIGGER bazaar_transfer_retry_placement_fence
BEFORE INSERT ON bazaar_authority_transfer_retries
FOR EACH ROW EXECUTE FUNCTION check_character_placement_fence();
