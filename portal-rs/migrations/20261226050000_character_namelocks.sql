-- Keep Game decisions independent of reversible owner receipts.
CREATE TABLE character_namelocks (
    character_id uuid NOT NULL,
    stream_id uuid PRIMARY KEY,
    decision_revision bigint NOT NULL CHECK (decision_revision BETWEEN 1 AND 9007199254740991),
    state text NOT NULL CHECK (state IN ('active','lifted','expired')),
    reason_code text NOT NULL CHECK (reason_code ~ '^[A-Z0-9_]{1,64}$'),
    expires_at timestamptz,
    UNIQUE (character_id, stream_id)
);

ALTER TABLE character_service_orders
    ADD COLUMN namelock_stream_id uuid,
    ADD COLUMN namelock_revision bigint,
    ADD COLUMN namelock_claim text,
    ADD FOREIGN KEY (character_id, namelock_stream_id)
        REFERENCES character_namelocks(character_id, stream_id),
    ADD CHECK (
        (namelock_stream_id IS NULL AND namelock_revision IS NULL AND namelock_claim IS NULL)
        OR (namelock_stream_id IS NOT NULL AND namelock_revision IS NOT NULL
            AND namelock_revision BETWEEN 1 AND 9007199254740991
            AND namelock_claim IS NOT NULL AND namelock_claim IN ('pending','consumed','released')
            AND financial_state='FREE' AND credit_from IS NULL AND credit_used_by IS NULL
            AND reservation_id IS NULL AND amount IS NULL AND product_id IS NULL AND product_version IS NULL)
    );

CREATE UNIQUE INDEX character_namelock_one_claim ON character_service_orders(namelock_stream_id)
    WHERE namelock_claim IN ('pending','consumed');

CREATE VIEW character_namelock_status AS
SELECT n.character_id,n.stream_id,n.decision_revision,n.reason_code,n.expires_at,
       CASE WHEN n.state='active' AND o.namelock_claim='consumed'
                  AND o.namelock_revision=n.decision_revision THEN 'lifted'
            ELSE n.state END AS state,
       o.operation_id IS NOT NULL AS claimed
FROM character_namelocks n LEFT JOIN character_service_orders o
  ON o.namelock_stream_id=n.stream_id AND o.namelock_claim IN ('pending','consumed');
