-- Private G-4 catalogue. These entries never join the Wiki publication tables.
CREATE TABLE achievement_catalogue_revisions (
    catalogue_revision text PRIMARY KEY CHECK (catalogue_revision ~ '^sha256:[0-9a-f]{64}$'),
    source_revision text NOT NULL CHECK (source_revision ~ '^[0-9a-f]{40}$'),
    artifact_sha256 text NOT NULL CHECK (artifact_sha256 ~ '^[0-9a-f]{64}$'),
    imported_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    activated_at timestamptz,
    activation_id bigint,
    CHECK ((activated_at IS NULL) = (activation_id IS NULL))
);
CREATE UNIQUE INDEX achievement_catalogue_one_active
    ON achievement_catalogue_revisions ((true)) WHERE activated_at IS NOT NULL;

CREATE TABLE achievement_catalogue_entries (
    catalogue_revision text NOT NULL REFERENCES achievement_catalogue_revisions,
    achievement_id text NOT NULL CHECK (
        octet_length(achievement_id) <= 160
        AND achievement_id ~ '^oteryn:achievement/[a-z0-9]+(_[a-z0-9]+)*$'
    ),
    name text NOT NULL CHECK (octet_length(name) BETWEEN 1 AND 128),
    version text NOT NULL CHECK (version ~ '^[A-Za-z0-9][A-Za-z0-9._:-]{0,127}$'),
    featureable boolean NOT NULL,
    PRIMARY KEY (catalogue_revision, achievement_id)
);

-- One V2 head per authority, including suppressions. The activation marker
-- records which catalogue was active at acceptance, even on a same-second cutover.
CREATE TABLE achievement_feed_heads (
    source_authority text NOT NULL,
    character_id uuid NOT NULL,
    epoch numeric(20,0) NOT NULL CHECK (epoch > 0),
    revision numeric(20,0) NOT NULL CHECK (revision > 0),
    observed bigint NOT NULL CHECK (observed >= 0),
    body jsonb NOT NULL CHECK (jsonb_typeof(body) = 'array' AND jsonb_array_length(body) <= 1),
    activation_id bigint,
    bound_world text,
    bound_character_revision text,
    PRIMARY KEY (source_authority, character_id)
);
CREATE SEQUENCE achievement_catalogue_activation_id;

INSERT INTO achievement_feed_heads(source_authority,character_id,epoch,revision,observed,body,bound_world,bound_character_revision)
SELECT source_authority,character_id,epoch,revision,observed,body,
       body->0->>'world_id',body->0->>'character_revision'
FROM public_character_families_v2 WHERE family='character_achievements';

CREATE TABLE achievement_feed_read_history (
    source_authority text NOT NULL,
    character_id uuid NOT NULL,
    ownership_generation jsonb NOT NULL,
    epoch numeric(20,0) NOT NULL,
    revision numeric(20,0) NOT NULL,
    last_updated_at bigint,
    PRIMARY KEY (source_authority, character_id)
);
