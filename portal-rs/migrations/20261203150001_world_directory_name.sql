-- PostgreSQL text cannot contain U+0000. Match Rust char::is_control for
-- the remaining C0 and C1 controls independently of the database locale.
CREATE FUNCTION client_directory_world_name_valid(label text) RETURNS boolean
LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE AS $$
    SELECT octet_length(label) BETWEEN 1 AND 96
       AND label COLLATE "C" !~ U&'[\0001-\001F\007F-\009F]';
$$;

-- Keep legacy labels for audited correction on populated installations.
-- All new or republished rows must satisfy the wire bounds.
ALTER TABLE world_status ADD CONSTRAINT world_status_directory_name
    CHECK (client_directory_world_name_valid(name)) NOT VALID;
