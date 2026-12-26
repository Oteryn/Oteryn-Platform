-- GPO-11 §10.1: the latest observation of active event instances per World and
-- Channel. The report is fenced by the current scope assignment and by the ready
-- runtime status revision it names. Additive.
CREATE TABLE native_event_instance_observations (
    world_id uuid NOT NULL,
    channel_id uuid NOT NULL,
    assignment_epoch numeric(20, 0) NOT NULL CHECK (assignment_epoch BETWEEN 1 AND 18446744073709551615),
    scope_ownership_generation numeric(20, 0) NOT NULL CHECK (scope_ownership_generation BETWEEN 1 AND 18446744073709551615),
    readiness_source_revision numeric(20, 0) NOT NULL CHECK (readiness_source_revision BETWEEN 1 AND 18446744073709551615),
    node_identity text NOT NULL,
    observed_at_ms bigint NOT NULL CHECK (observed_at_ms >= 0),
    observation_json text NOT NULL CHECK (octet_length(observation_json) <= 24576),
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (world_id, channel_id)
);
