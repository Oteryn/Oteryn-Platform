-- Minimal source checkpoint. Death bodies remain in the G-4 projection.
CREATE TABLE stats_watch_death_cursors (
    character_id uuid PRIMARY KEY,
    checked_at timestamptz NOT NULL DEFAULT '-infinity',
    checkpoint jsonb
);
CREATE INDEX stats_watch_death_cursors_poll ON stats_watch_death_cursors (checked_at, character_id);

INSERT INTO stats_watch_death_cursors (character_id)
SELECT DISTINCT target_id FROM stats_watches WHERE target_kind='character' AND event_kind='death'
ON CONFLICT DO NOTHING;
