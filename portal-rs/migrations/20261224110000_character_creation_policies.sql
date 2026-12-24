-- Game's per-World rule for the vocation at character creation, as last published.
-- A World without a row requires the vocation. No foreign key: the rule is Game's
-- fact about a World id and outlives a registry row.
CREATE TABLE character_creation_policies (
    world_id uuid PRIMARY KEY,
    vocation_at_creation text NOT NULL CHECK (vocation_at_creation IN ('REQUIRED','FORBIDDEN')),
    policy_revision bigint NOT NULL CHECK (policy_revision > 0),
    observed_at bigint NOT NULL CHECK (observed_at >= 0),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    updated_at timestamptz NOT NULL DEFAULT clock_timestamp()
);
