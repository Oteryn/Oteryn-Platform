-- Existing immutable receipts remain the canonical record. The marker identifies
-- the operation in dispute. A NULL marker on invalid work means unknown or
-- multiple operations, which a single candidate cannot reconcile.
ALTER TABLE plat3_closure_work ADD COLUMN receipt_conflict_operation_id uuid;

-- A legacy quarantine with just one possible operation has known provenance.
WITH single_command AS (
    SELECT c.termination_id
    FROM plat3_closure_commands c JOIN plat3_closure_work w USING(termination_id)
    WHERE w.invalid
    GROUP BY c.termination_id
    HAVING count(*)=1
)
UPDATE plat3_closure_work w SET receipt_conflict_operation_id=c.operation_id
FROM single_command s JOIN plat3_closure_commands c USING(termination_id)
WHERE w.termination_id=s.termination_id;

CREATE TABLE plat3_closure_receipt_conflicts (
    operation_id uuid NOT NULL REFERENCES plat3_closure_receipts(operation_id),
    receipt_sha256 bytea NOT NULL CHECK (octet_length(receipt_sha256)=32),
    receipt bytea NOT NULL CHECK (octet_length(receipt) BETWEEN 1 AND 2048),
    PRIMARY KEY (operation_id,receipt_sha256)
);

CREATE TABLE plat3_closure_projection_evidence (
    account_id uuid NOT NULL REFERENCES accounts(id),
    epoch numeric(20,0) NOT NULL CHECK (epoch>0),
    revision numeric(20,0) NOT NULL CHECK (revision>0),
    snapshot_sha256 bytea NOT NULL CHECK (octet_length(snapshot_sha256)=32),
    snapshot bytea NOT NULL CHECK (octet_length(snapshot) BETWEEN 1 AND 2048),
    PRIMARY KEY (account_id,epoch,revision,snapshot_sha256)
);

INSERT INTO plat3_closure_projection_evidence(account_id,epoch,revision,snapshot_sha256,snapshot)
SELECT s.account_id,s.epoch::numeric,s.revision::numeric,sha256(s.snapshot),s.snapshot
FROM plat3_closure_snapshots s
WHERE s.invalid OR EXISTS (
    SELECT 1 FROM plat3_closure_work w WHERE w.account_id=s.account_id AND w.invalid
);

CREATE TRIGGER plat3_closure_receipt_conflict_immutable
    BEFORE UPDATE OR DELETE ON plat3_closure_receipt_conflicts
    FOR EACH ROW EXECUTE FUNCTION plat3_closure_immutable();

CREATE TRIGGER plat3_closure_projection_evidence_immutable
    BEFORE UPDATE OR DELETE ON plat3_closure_projection_evidence
    FOR EACH ROW EXECUTE FUNCTION plat3_closure_immutable();
