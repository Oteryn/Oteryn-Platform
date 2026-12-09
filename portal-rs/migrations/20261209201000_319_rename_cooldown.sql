-- Publish configuration by inserting a greater policy revision. Each rename
-- order keeps the exact duration used at issuance, even after policy changes.
CREATE TABLE character_rename_cooldown_policies (
    revision bigint PRIMARY KEY CHECK (revision > 0),
    duration_seconds integer NOT NULL CHECK (duration_seconds BETWEEN 1 AND 31536000)
);
INSERT INTO character_rename_cooldown_policies VALUES (1, 86400);

ALTER TABLE character_service_orders
    ADD COLUMN rename_cooldown_policy_revision bigint
        REFERENCES character_rename_cooldown_policies(revision),
    ADD COLUMN rename_cooldown_seconds integer,
    ADD COLUMN rename_confirmed_name text,
    ADD CONSTRAINT character_service_rename_cooldown_pair CHECK (
        (rename_cooldown_policy_revision IS NULL AND rename_cooldown_seconds IS NULL)
        OR (rename_cooldown_policy_revision IS NOT NULL AND rename_cooldown_seconds IS NOT NULL
            AND rename_cooldown_seconds BETWEEN 1 AND 31536000)
    );

CREATE INDEX character_service_rename_cooldown_policy
    ON character_service_orders(rename_cooldown_policy_revision)
    WHERE rename_cooldown_policy_revision IS NOT NULL;
