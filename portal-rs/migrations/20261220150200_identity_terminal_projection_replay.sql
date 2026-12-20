-- Retain the identity of an archived publication for exact replay.
ALTER TABLE plat3_closure_terminal_projections
    ADD COLUMN snapshot_sha256 bytea CHECK (octet_length(snapshot_sha256) = 32);
