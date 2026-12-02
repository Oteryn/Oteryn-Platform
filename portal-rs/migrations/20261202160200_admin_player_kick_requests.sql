CREATE TABLE admin_player_kick_requests (
    id uuid PRIMARY KEY CHECK (uuid_extract_version(id) IS NOT DISTINCT FROM 7),
    actor_id uuid NOT NULL,
    target_id uuid NOT NULL,
    reason_hash bytea NOT NULL CHECK (octet_length(reason_hash) = 32),
    generation bigint NOT NULL CHECK (generation > 0)
);
