ALTER TABLE status_maintenance
    ADD COLUMN revision integer NOT NULL DEFAULT 1 CHECK (revision BETWEEN 1 AND 100),
    ADD COLUMN cancelled boolean NOT NULL DEFAULT false,
    ADD COLUMN previous_starts timestamptz[] NOT NULL DEFAULT '{}',
    ADD COLUMN previous_ends timestamptz[] NOT NULL DEFAULT '{}',
    ADD CONSTRAINT status_maintenance_history CHECK (
        cardinality(previous_starts) = cardinality(previous_ends)
        AND revision = 1 + cardinality(previous_starts) + cancelled::integer
    );
