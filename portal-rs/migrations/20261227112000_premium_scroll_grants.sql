-- Final decisions for Premium scrolls used in the game
-- (OTERYN_GAME_PREMIUM_SCROLL_GRANT_V1). The days themselves are one ordinary
-- premium_ledger grant whose request_id is the receipt; this table keeps the
-- request and the answer, so a repeat gets the same bytes.
CREATE TABLE premium_scroll_grants (
    receipt_id uuid PRIMARY KEY CHECK (uuid_extract_version(receipt_id) = 7),
    -- Without a foreign key: an account the Platform does not know is refused, and
    -- that refusal is final too.
    account_id uuid NOT NULL CHECK (uuid_extract_version(account_id) = 7),
    character_id uuid NOT NULL,
    world_id uuid NOT NULL,
    -- The used stack; several receipts may name one.
    item_instance_id uuid NOT NULL,
    days integer NOT NULL CHECK (days = 30),
    result text NOT NULL CHECK (result IN ('GRANTED', 'REFUSED')),
    reason text CHECK (reason IN ('LIMIT_REACHED', 'ACCOUNT_NOT_ELIGIBLE')),
    ledger_request_id uuid UNIQUE REFERENCES premium_ledger(request_id),
    decided_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    CHECK ((result = 'GRANTED') = (reason IS NULL)),
    CHECK ((result = 'GRANTED') = (ledger_request_id IS NOT NULL)),
    CHECK (ledger_request_id = receipt_id)
);
CREATE INDEX premium_scroll_grants_account ON premium_scroll_grants(account_id, decided_at);
CREATE TRIGGER premium_scroll_grants_immutable BEFORE UPDATE OR DELETE ON premium_scroll_grants
    FOR EACH ROW EXECUTE FUNCTION premium_immutable();
