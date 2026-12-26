-- ADM-03 `stop` and `restart`: a dry run brings back the host's signed impact
-- preview, and only a confirmed preview becomes the real command. Additive;
-- existing rows keep their meaning.
ALTER TABLE admin_host_lifecycle_commands
    DROP CONSTRAINT admin_host_lifecycle_commands_verb_check;
ALTER TABLE admin_host_lifecycle_commands
    ADD CONSTRAINT admin_host_lifecycle_commands_verb_check
        CHECK (verb IN ('status', 'start', 'stop', 'restart')),
    ADD COLUMN dry_run boolean NOT NULL DEFAULT false,
    ADD COLUMN drain_receipt text CHECK (drain_receipt ~ '^[0-9a-f]{64}$'),
    ADD COLUMN preview_command_id text REFERENCES admin_host_lifecycle_commands,
    ADD COLUMN preview_digest text CHECK (preview_digest ~ '^[0-9a-f]{64}$'),
    ADD CONSTRAINT admin_host_lifecycle_transition_check CHECK (
        CASE
            WHEN verb NOT IN ('stop', 'restart') THEN
                NOT dry_run AND num_nonnulls(drain_receipt, preview_command_id,
                    preview_digest) = 0
            WHEN dry_run THEN
                num_nulls(drain_receipt, step_up_at) = 0
                AND num_nonnulls(preview_command_id, preview_digest) = 0
            ELSE
                num_nulls(drain_receipt, step_up_at, preview_command_id,
                    preview_digest) = 0
        END);
-- One preview allows one command.
CREATE UNIQUE INDEX admin_host_lifecycle_commands_preview_idx
    ON admin_host_lifecycle_commands (preview_command_id) WHERE preview_command_id IS NOT NULL;

CREATE TABLE admin_host_lifecycle_previews (
    command_id text PRIMARY KEY REFERENCES admin_host_lifecycle_commands,
    host_id text NOT NULL REFERENCES admin_host_lifecycle_hosts,
    requester uuid NOT NULL,
    digest text NOT NULL CHECK (digest ~ '^[0-9a-f]{64}$'),
    expected_revision text NOT NULL CHECK (expected_revision ~ '^[0-9a-f]{64}$'),
    affected_world_id text CHECK (affected_world_id ~ '^[A-Za-z0-9_-]{1,128}$'),
    active_sessions bigint NOT NULL CHECK (active_sessions BETWEEN 0 AND 9007199254740991),
    expires_at bigint NOT NULL
);
CREATE INDEX admin_host_lifecycle_previews_current_idx
    ON admin_host_lifecycle_previews (host_id, expires_at DESC);
