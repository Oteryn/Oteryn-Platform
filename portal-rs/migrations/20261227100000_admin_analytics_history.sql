-- Verified answers of the signed analytics reads, one row per World, form and bucket.
-- `rows` keeps the Game rows of the bucket unchanged, decimals included.
-- `item_type` is empty unless the form was asked about one item type.
CREATE TABLE admin_control_analytics_buckets (
    world_id text NOT NULL CHECK (octet_length(world_id) BETWEEN 1 AND 256),
    query_id text NOT NULL CHECK (query_id ~ '^[a-z_]{1,64}$'),
    grain text NOT NULL CHECK (grain IN ('hour', 'day')),
    item_type text NOT NULL DEFAULT '' CHECK (item_type ~ '^[0-9]{0,10}$'),
    bucket timestamptz NOT NULL,
    rows jsonb NOT NULL CHECK (jsonb_typeof(rows) = 'array' AND rows <> '[]'),
    request_id uuid NOT NULL,
    completeness text NOT NULL CHECK (completeness IN (
        'PROVEN_COMPLETE_FOR_DECLARED_DURABLE_SCOPE', 'NO_KNOWN_GAP_BEST_EFFORT',
        'PARTIAL', 'UNKNOWN')),
    metric_revision text NOT NULL,
    watermark timestamptz,
    observed_at timestamptz NOT NULL,
    PRIMARY KEY (world_id, query_id, grain, item_type, bucket)
);
CREATE INDEX admin_control_analytics_buckets_retention
    ON admin_control_analytics_buckets (bucket);
