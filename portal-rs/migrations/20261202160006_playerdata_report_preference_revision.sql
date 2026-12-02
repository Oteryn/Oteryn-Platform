ALTER TABLE pd_report_preferences
    ADD COLUMN revision bigint NOT NULL DEFAULT 1 CHECK (revision > 0);
