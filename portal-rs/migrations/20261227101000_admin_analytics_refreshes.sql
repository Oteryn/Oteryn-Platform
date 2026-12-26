-- One staff request to refresh the analytics of a World. Every query in it is signed
-- for that staff member; `actor` is needed to read the verified answer back.
CREATE TABLE admin_control_analytics_refreshes (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    actor uuid NOT NULL,
    world_id text NOT NULL CHECK (octet_length(world_id) BETWEEN 1 AND 256),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    expires_at timestamptz NOT NULL,
    closed_at timestamptz,
    CHECK (expires_at > created_at)
);
-- One open refresh per World keeps one query in flight per World and form.
CREATE UNIQUE INDEX admin_control_analytics_refreshes_open
    ON admin_control_analytics_refreshes (world_id) WHERE closed_at IS NULL;

CREATE TABLE admin_control_analytics_refresh_items (
    refresh_id uuid NOT NULL
        REFERENCES admin_control_analytics_refreshes (id) ON DELETE CASCADE,
    query_id text NOT NULL CHECK (query_id ~ '^[a-z_]{1,64}$'),
    position smallint NOT NULL,
    params jsonb NOT NULL,
    state text NOT NULL CHECK (state IN (
        'waiting', 'sending', 'sent', 'stored', 'refused', 'expired', 'skipped')),
    changed_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    request_id uuid,
    code text,
    completeness text,
    metric_revision text,
    watermark timestamptz,
    observed_at timestamptz,
    PRIMARY KEY (refresh_id, query_id),
    CHECK (state NOT IN ('sent', 'stored') OR request_id IS NOT NULL),
    CHECK (state <> 'stored' OR (completeness IS NOT NULL AND observed_at IS NOT NULL))
);
