-- Historical sampling consent is separate from publishing current skills.
-- A withdrawal deletes the consent row, its samples and its queued handoffs.
CREATE TABLE stats_g4_opt_ins (
    character_id uuid PRIMARY KEY,
    account_id uuid NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    opted_in_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    last_authority text,
    last_epoch numeric(20,0),
    last_revision numeric(20,0),
    last_character_revision numeric(20,0),
    last_observed bigint,
    last_level bigint,
    last_ownership_epoch text,
    last_privacy_revision bigint,
    last_privacy_at timestamptz
);
CREATE INDEX stats_g4_opt_ins_account ON stats_g4_opt_ins (account_id);
CREATE INDEX stats_g4_profile_privacy_time ON character_profiles (account_id, updated_at DESC);

CREATE TABLE stats_g4_daily (
    character_id uuid NOT NULL REFERENCES stats_g4_opt_ins(character_id) ON DELETE CASCADE,
    day date NOT NULL,
    observed bigint NOT NULL CHECK (observed > 0),
    world uuid NOT NULL,
    source_authority text NOT NULL,
    epoch numeric(20,0) NOT NULL,
    revision numeric(20,0) NOT NULL,
    level bigint NOT NULL CHECK (level BETWEEN 1 AND 4294967295),
    experience numeric(20,0) NOT NULL CHECK (experience >= 0),
    skills jsonb NOT NULL CHECK (jsonb_typeof(skills) = 'object'),
    PRIMARY KEY (character_id, day)
);
CREATE INDEX stats_g4_daily_retention ON stats_g4_daily (day, character_id);

-- Level-up handoff. The consumer must requalify the cut and current consent
-- and privacy before dispatch. The source key survives polling retries.
CREATE TABLE stats_g4_watch_events (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    character_id uuid NOT NULL REFERENCES stats_g4_opt_ins(character_id) ON DELETE CASCADE,
    source_authority text NOT NULL,
    epoch numeric(20,0) NOT NULL,
    revision numeric(20,0) NOT NULL,
    observed bigint NOT NULL CHECK (observed > 0),
    ownership_epoch text NOT NULL,
    privacy_revision bigint NOT NULL,
    privacy_at timestamptz NOT NULL,
    UNIQUE (character_id, source_authority, epoch, revision)
);
CREATE INDEX stats_g4_watch_events_retention ON stats_g4_watch_events (observed, id);
