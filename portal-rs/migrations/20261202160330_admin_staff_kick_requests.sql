-- A replay returns the original fence without invalidating later admissions.
CREATE TABLE staff_kick_requests (
    request_id uuid PRIMARY KEY CHECK (uuid_extract_version(request_id) IS NOT DISTINCT FROM 7),
    actor_id uuid NOT NULL,
    target_id uuid NOT NULL,
    reason_digest bytea NOT NULL CHECK (octet_length(reason_digest) = 32),
    generation bigint NOT NULL CHECK (generation > 0)
);
