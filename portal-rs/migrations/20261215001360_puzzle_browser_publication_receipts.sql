-- Keep fingerprints of private puzzle inputs out of staff audit exports.
-- A staged CLI replacement can remove the slot while the receipt remains valid.
CREATE TABLE puzzle_browser_publication_receipts (
    actor uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    request_sha256 bytea NOT NULL CHECK (octet_length(request_sha256) = 32),
    puzzle_id uuid NOT NULL UNIQUE,
    PRIMARY KEY (actor, request_sha256)
);
