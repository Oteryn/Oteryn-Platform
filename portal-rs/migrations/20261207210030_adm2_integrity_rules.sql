CREATE TABLE IF NOT EXISTS admin_integrity_rules (
    id uuid PRIMARY KEY DEFAULT uuidv7(),
    archived_at timestamptz
);

CREATE TABLE IF NOT EXISTS admin_integrity_rule_versions (
    rule_id uuid NOT NULL REFERENCES admin_integrity_rules(id),
    version integer NOT NULL CHECK (version > 0),
    config jsonb NOT NULL CHECK (jsonb_typeof(config) = 'object'),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    shadow_days integer NOT NULL CHECK (shadow_days BETWEEN 7 AND 14),
    promoted_at timestamptz,
    PRIMARY KEY (rule_id, version),
    CHECK (promoted_at IS NULL OR promoted_at >= created_at + shadow_days * interval '24 hours')
);

CREATE TABLE IF NOT EXISTS admin_integrity_evaluations (
    id uuid NOT NULL UNIQUE DEFAULT uuidv7(),
    rule_id uuid NOT NULL,
    version integer NOT NULL,
    window_start timestamptz NOT NULL,
    mode text NOT NULL CHECK (mode IN ('shadow', 'active')),
    status text NOT NULL CHECK (status IN ('no_data', 'clear', 'hit')),
    hit_count integer NOT NULL CHECK ((status = 'hit' AND hit_count > 0)
        OR (status <> 'hit' AND hit_count = 0)),
    acknowledged_at timestamptz,
    evaluated_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    CHECK (acknowledged_at IS NULL OR (mode = 'active' AND status = 'hit')),
    PRIMARY KEY (rule_id, version, window_start, mode),
    FOREIGN KEY (rule_id, version) REFERENCES admin_integrity_rule_versions(rule_id, version)
);
CREATE INDEX IF NOT EXISTS admin_integrity_alerts_idx
    ON admin_integrity_evaluations (mode, (status = 'hit'), window_start DESC, id DESC);

ALTER TABLE admin_integrity_cases ADD COLUMN IF NOT EXISTS alert_id uuid
    REFERENCES admin_integrity_evaluations(id);
CREATE INDEX IF NOT EXISTS admin_integrity_cases_alert_idx
    ON admin_integrity_cases (alert_id);

WITH templates(id, kind, name, threshold, window_days) AS (VALUES
    ('0193e000-0000-7000-8000-000000002301'::uuid, 'item_supply', 'Daily item supply increase', 50, 1),
    ('0193e000-0000-7000-8000-000000002302'::uuid, 'market_price', 'Market price deviation', 3, 7),
    ('0193e000-0000-7000-8000-000000002303'::uuid, 'wealth', 'Daily character wealth increase', 1000000, 1)
), rules AS (
    INSERT INTO admin_integrity_rules(id) SELECT id FROM templates
    ON CONFLICT (id) DO NOTHING RETURNING id
)
INSERT INTO admin_integrity_rule_versions(rule_id, version, config, shadow_days)
SELECT t.id, 1, jsonb_build_object('kind', t.kind, 'name', t.name, 'threshold', t.threshold,
    'window_days', t.window_days, 'world', '', 'vocation', '', 'min_level', '', 'max_level', ''), 7
FROM templates t JOIN rules r USING(id);
