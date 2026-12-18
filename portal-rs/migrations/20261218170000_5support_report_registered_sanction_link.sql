-- A registered N009 character sanction has a stable Platform identity in the
-- appeal workflow. Let a player report link to it like the other stored shapes.
ALTER TABLE player_reports
    ADD COLUMN registered_sanction_id uuid REFERENCES support_appeal_workflows(sanction_id) ON DELETE SET NULL,
    ADD CONSTRAINT player_reports_registered_sanction_link CHECK (
        registered_sanction_id IS NULL OR (sanction_id IS NULL AND enforcement_decision_id IS NULL)
    );

CREATE INDEX player_reports_registered_sanction_id_idx
    ON player_reports (registered_sanction_id) WHERE registered_sanction_id IS NOT NULL;
