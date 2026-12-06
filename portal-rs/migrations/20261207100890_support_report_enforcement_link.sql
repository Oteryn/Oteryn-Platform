ALTER TABLE player_reports
    ADD COLUMN enforcement_decision_id uuid REFERENCES support_enforcement_decisions(id) ON DELETE SET NULL,
    ADD CONSTRAINT player_reports_one_sanction_link CHECK (sanction_id IS NULL OR enforcement_decision_id IS NULL);

CREATE INDEX player_reports_enforcement_decision_id_idx
    ON player_reports (enforcement_decision_id) WHERE enforcement_decision_id IS NOT NULL;
