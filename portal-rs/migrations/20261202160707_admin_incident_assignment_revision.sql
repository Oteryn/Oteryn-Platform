ALTER TABLE admin_incident_cases
    ADD COLUMN assignment_revision bigint NOT NULL DEFAULT 1 CHECK (assignment_revision > 0);
