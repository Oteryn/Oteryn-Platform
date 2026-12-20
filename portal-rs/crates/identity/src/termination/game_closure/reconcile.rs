//! Local operator recovery from a superseding, independently published Game cut.
use super::*;
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Debug, Serialize)]
pub struct Quarantine {
    pub operation_id: Option<Uuid>,
    pub receipt_quarantined: bool,
    pub projection_quarantined: bool,
    pub receipt_sha256: Option<String>,
    pub projection_sha256: Option<String>,
}

#[derive(sqlx::FromRow)]
struct Work {
    account_id: Uuid,
    status: String,
    generation: i64,
    current_generation: i64,
    scheduled_for: OffsetDateTime,
    cancelled: bool,
    finalized: bool,
    resolution: Option<String>,
    close_operation_id: Option<Uuid>,
    operation_id: Option<Uuid>,
    receipt_quarantined: bool,
    receipt_conflict_operation_id: Option<Uuid>,
    projection_quarantined: bool,
    receipt_sha256: Option<String>,
    projection_sha256: Option<String>,
}

#[derive(sqlx::FromRow)]
pub(super) struct RetainedReceipt {
    intent: Vec<u8>,
    intent_sha256: Vec<u8>,
    receipt: Vec<u8>,
    signature: Vec<u8>,
    pub(super) receipt_sha256: Vec<u8>,
}

impl RetainedReceipt {
    pub(super) async fn load(
        tx: &mut Transaction<'_, Postgres>,
        operation: Uuid,
        termination: Uuid,
    ) -> Result<Self> {
        sqlx::query_as(
            "SELECT c.intent,c.intent_sha256,r.receipt,r.signature,r.receipt_sha256
             FROM plat3_closure_commands c JOIN plat3_closure_current_receipts r USING(operation_id)
             WHERE c.operation_id=$1 AND c.termination_id=$2",
        )
        .bind(operation)
        .bind(termination)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(Error::UnknownState)
    }

    pub(super) fn verify(&self, authority: &str, current: u64) -> Result<(Intent, Receipt, bool)> {
        if digest(&self.intent) != self.intent_sha256
            || digest(&self.receipt) != self.receipt_sha256
            || publication_digest(&self.receipt) != self.signature
        {
            return Err(Error::UnknownState);
        }
        let intent = Intent::parse(&self.intent)?;
        let receipt = Receipt::parse(&self.receipt)?;
        let historical = bind_retained_receipt(&receipt, &intent, current)?;
        if receipt.source_authority != authority || receipt.outcome != "COMMITTED" {
            return Err(Error::UnknownState);
        }
        Ok((intent, receipt, historical))
    }
}

pub(super) enum ProjectionUse<'a> {
    Worker,
    FirstReceipt,
    Operator(&'a [u8]),
}

impl GameBoundary {
    /// Inspect one termination by reference using the same audit permission as
    /// the account closure status page. No publication bytes leave this command.
    pub async fn inspect_quarantine(
        &self,
        pool: &PgPool,
        actor: Uuid,
        termination: Uuid,
    ) -> Result<Option<Quarantine>> {
        self.settings.ready()?;
        wire::id(&termination.to_string())?;
        let mut tx = pool.begin().await?;
        authorize(&mut tx, actor, false).await?;
        let work = quarantined_work(&mut tx, termination).await?;
        Ok(work.map(|work| Quarantine {
            operation_id: work.operation_id,
            receipt_quarantined: work.receipt_quarantined,
            projection_quarantined: work.projection_quarantined,
            receipt_sha256: work.receipt_sha256,
            projection_sha256: work.projection_sha256,
        }))
    }

    /// Release only the inspected projection cut. The existing worker still
    /// owns cancellation, finalization and all of their normal prerequisites.
    pub async fn reconcile_quarantine(
        &self,
        pool: &PgPool,
        actor: Uuid,
        termination: Uuid,
        expected_projection_sha256: &[u8],
    ) -> Result<bool> {
        self.settings.ready()?;
        wire::id(&termination.to_string())?;
        if expected_projection_sha256.len() != 32 {
            return Err(Error::InvalidInput);
        }
        let mut tx = pool.begin().await?;
        authorize(&mut tx, actor, true).await?;
        let account: Option<Uuid> =
            sqlx::query_scalar("SELECT account_id FROM plat3_closure_work WHERE termination_id=$1")
                .bind(termination)
                .fetch_optional(&mut *tx)
                .await?;
        let Some(account) = account else {
            return Ok(false);
        };
        // Restore dispositions hold the restore fence before touching accounts or RBAC.
        oteryn_db::mutation_budget(&mut tx).await?;
        lock_restore(&mut tx).await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        // Match the admin RBAC mutation protocol: order account locks by UUID,
        // then acquire the role mutation fence and recheck grants.
        sqlx::query("SELECT id FROM accounts WHERE id=ANY($1) ORDER BY id FOR UPDATE")
            .bind(&[actor, account][..])
            .execute(&mut *tx)
            .await?;
        sqlx::query("SELECT pg_advisory_xact_lock(71010)")
            .execute(&mut *tx)
            .await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        authorize(&mut tx, actor, true).await?;
        let Some(work) = quarantined_work(&mut tx, termination).await? else {
            return Ok(false);
        };

        let proof = self
            .verify_reconciliation(&mut tx, termination, &work, expected_projection_sha256)
            .await;
        let decision = match proof {
            Ok(proof) => {
                archive_current_projection(&mut tx, account).await?;
                sqlx::query("UPDATE plat3_closure_work SET invalid=false,receipt_conflict_operation_id=NULL WHERE termination_id=$1 AND invalid")
                    .bind(termination).execute(&mut *tx).await?;
                sqlx::query("UPDATE plat3_closure_snapshots SET invalid=false WHERE account_id=$1 AND invalid")
                    .bind(account).execute(&mut *tx).await?;
                Ok(proof)
            }
            Err(error @ (Error::UnknownState | Error::Conflict | Error::InvalidInput)) => {
                Err(error)
            }
            Err(error) => return Err(error),
        };
        let (action, after) = match &decision {
            Ok(proof) => ("account.closure.reconciled", proof.clone()),
            Err(_) => (
                "account.closure.reconciliation_pending",
                json!({"requested_projection_sha256": wire::hex(expected_projection_sha256)}),
            ),
        };
        sqlx::query("INSERT INTO audit_log(actor,action,target,before,after,request_id) VALUES($1,$2,$3,$4,$5,$6)")
            .bind(actor)
            .bind(action)
            .bind(termination.to_string())
            .bind(json!({
                "operation_id": work.operation_id,
                "receipt_quarantined": work.receipt_quarantined,
                "projection_quarantined": work.projection_quarantined,
            }))
            .bind(after)
            .bind(Uuid::now_v7())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        decision.map(|_| true)
    }

    async fn verify_reconciliation(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        termination: Uuid,
        work: &Work,
        expected_projection_sha256: &[u8],
    ) -> Result<Value> {
        let operation = work.operation_id.ok_or(Error::UnknownState)?;
        if work.receipt_quarantined && work.receipt_conflict_operation_id != Some(operation) {
            // Historical quarantines with unknown provenance and conflicts on
            // more than one operation cannot be cleared by one receipt.
            return Err(Error::UnknownState);
        }
        let generation = match (
            work.cancelled,
            work.finalized,
            work.resolution.as_deref(),
            work.status.as_str(),
        ) {
            (false, false, None, "active" | "suspended") => work.generation,
            (true, false, Some("CANCEL"), "active" | "suspended")
            | (false, true, Some("FINALIZE"), "closed") => {
                work.generation.checked_add(1).ok_or(Error::UnknownState)?
            }
            _ => return Err(Error::UnknownState),
        };
        if work.current_generation != generation {
            return Err(Error::UnknownState);
        }

        let current = self.recovery(tx).await?;
        let retained = RetainedReceipt::load(tx, operation, termination).await?;
        let (intent, receipt, historical) = retained.verify(&self.authority, current)?;
        if intent.operation_id != operation.to_string()
            || intent.termination_id != termination.to_string()
            || intent.account_id != work.account_id.to_string()
            || intent.lifecycle_generation != generation.to_string()
            || intent.scheduled_for != work.scheduled_for.unix_timestamp().to_string()
            || intent.decision != work.resolution
            || (work.resolution.is_some()
                && intent.close_operation_id != work.close_operation_id.map(|id| id.to_string()))
        {
            return Err(Error::UnknownState);
        }

        let (projection, wm) = self
            .require_published_decision(
                tx,
                &receipt,
                &retained.receipt_sha256,
                (current, historical),
                ProjectionUse::Operator(expected_projection_sha256),
            )
            .await?;
        Ok(json!({
            "operation_id": operation,
            "receipt_sha256": wire::hex(&retained.receipt_sha256),
            "projection_sha256": wire::hex(expected_projection_sha256),
            "projection_epoch": wm.projection_epoch,
            "projection_revision": projection.projection_revision,
            "watermark_complete_through": wm.complete_through,
            "recovery_generation": current,
        }))
    }

    pub(super) async fn require_published_decision(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        receipt: &Receipt,
        hash: &[u8],
        (current, historical): (u64, bool),
        purpose: ProjectionUse<'_>,
    ) -> Result<(Projection, Watermark)> {
        let result = receipt.result_data.as_ref().ok_or(Error::UnknownState)?;
        let account = wire::id(&result.account_id)?;
        let (wm, now) = self.fresh_watermark(tx).await?;
        let (raw, integrity, invalid, supersedes_quarantine): (Vec<u8>, Vec<u8>, bool, bool) =
            sqlx::query_as(
                "SELECT s.snapshot,s.signature,s.invalid,NOT EXISTS(
                     SELECT 1 FROM plat3_closure_projection_evidence e WHERE e.account_id=s.account_id
                       AND (e.epoch,e.revision)>=(s.epoch::numeric,s.revision::numeric))
                 FROM plat3_closure_snapshots s WHERE s.account_id=$1 FOR UPDATE",
            )
            .bind(account)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or(Error::UnknownState)?;
        let usable = match purpose {
            ProjectionUse::Worker => !invalid,
            // A superseding cut can qualify the receipt for operator review.
            ProjectionUse::FirstReceipt => !invalid || supersedes_quarantine,
            ProjectionUse::Operator(expected_hash) => {
                supersedes_quarantine && digest(&raw) == expected_hash
            }
        };
        if !usable || publication_digest(&raw) != integrity {
            return Err(Error::UnknownState);
        }
        let projection = Projection::parse(&raw)?;
        require_matching_projection(&projection, &wm, receipt, result, hash, historical)?;
        if receipt.command == "CloseAccount" {
            let proof_floor = self
                .close_proof_floor(tx, current, historical, &projection)
                .await?;
            self.require_detached_portfolio(tx, account, receipt, result, now, proof_floor)
                .await?;
        }
        Ok((projection, wm))
    }

    async fn fresh_watermark(
        &self,
        tx: &mut Transaction<'_, Postgres>,
    ) -> Result<(Watermark, u64)> {
        let (epoch, raw, signature, invalid): (String, Option<Vec<u8>>, Option<Vec<u8>>, bool) =
            sqlx::query_as(
                "SELECT highest_epoch,watermark,signature,invalid FROM plat3_closure_feed WHERE id=1 FOR UPDATE",
            )
            .fetch_one(&mut **tx)
            .await?;
        let raw = raw.ok_or(Error::UnknownState)?;
        if invalid || publication_digest(&raw) != signature.ok_or(Error::UnknownState)? {
            return Err(Error::UnknownState);
        }
        let wm = Watermark::parse(&raw)?;
        let now = now(tx).await?;
        if wm.source_authority != self.authority
            || wm.projection_epoch != epoch
            || !wm.fresh(now)?
            || now
                .saturating_add(1)
                .saturating_sub(wire::number(&wm.complete_through, false)?)
                > self.limits.stale_seconds
        {
            return Err(Error::UnknownState);
        }
        Ok((wm, now))
    }
}

pub(super) fn bind_retained_receipt(
    receipt: &Receipt,
    intent: &Intent,
    current: u64,
) -> Result<bool> {
    let decided_generation = wire::number(&receipt.recovery_generation, true)?;
    if decided_generation > current {
        return Err(Error::Conflict);
    }
    receipt.bind(intent, decided_generation)?;
    Ok(decided_generation < current)
}

fn require_matching_projection(
    projection: &Projection,
    wm: &Watermark,
    receipt: &Receipt,
    result: &wire::ClosureResult,
    receipt_hash: &[u8],
    historical: bool,
) -> Result<()> {
    let record = projection.closures.first().ok_or(Error::UnknownState)?;
    let observed = wire::number(&projection.source_observed_at, false)?;
    if projection.account_id != result.account_id
        || projection.source_authority != wm.source_authority
        || projection.projection_epoch != wm.projection_epoch
        || observed > wire::number(&wm.complete_through, false)?
        || observed < wire::number(&receipt.decided_at, false)?
        || record.termination_id != result.termination_id
        || record.operation_id != receipt.operation_id
        || record.lifecycle_generation != result.lifecycle_generation
        || record.closure_state != result.closure_state
        || record.receipt_digest != wire::hex(receipt_hash)
        || record.proof_sha256 != result.proof_sha256
        // A new epoch must independently attest the surviving receipt.
        || (historical
            && wire::number(&projection.projection_epoch, true)?
                <= wire::number(&result.projection_epoch, true)?)
    {
        return Err(Error::UnknownState);
    }
    Ok(())
}

async fn authorize(tx: &mut Transaction<'_, Postgres>, actor: Uuid, apply: bool) -> Result<()> {
    let allowed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM accounts WHERE id=$1 AND status='active')
           AND (SELECT count(DISTINCT p.permission)
                FROM account_roles r JOIN role_permissions p USING(role_id)
                WHERE r.account_id=$1 AND (p.permission IN ('admin.access','audit.view')
                    OR ($2 AND p.permission='admin.roles.manage'))) = CASE WHEN $2 THEN 3 ELSE 2 END",
    )
    .bind(actor)
    .bind(apply)
    .fetch_one(&mut **tx)
    .await?;
    if allowed {
        Ok(())
    } else {
        Err(Error::Unauthorized)
    }
}

async fn quarantined_work(
    tx: &mut Transaction<'_, Postgres>,
    termination: Uuid,
) -> Result<Option<Work>> {
    Ok(sqlx::query_as(
        "SELECT w.account_id,a.status,w.generation,l.generation AS current_generation,
                t.scheduled_for,t.cancelled_at IS NOT NULL AS cancelled,t.finalized_at IS NOT NULL AS finalized,
                w.resolution,w.close_operation_id,c.operation_id,w.invalid AS receipt_quarantined,
                w.receipt_conflict_operation_id,coalesce(s.invalid,false) AS projection_quarantined,
                encode(r.receipt_sha256,'hex') AS receipt_sha256,encode(sha256(s.snapshot),'hex') AS projection_sha256
         FROM plat3_closure_work w
         JOIN accounts a ON a.id=w.account_id
         JOIN plat3_closure_lifecycle l USING(account_id)
         JOIN account_terminations t ON t.id=w.termination_id AND t.account_id=w.account_id
         LEFT JOIN plat3_closure_snapshots s ON s.account_id=w.account_id
            AND w.generation=(SELECT max(latest.generation) FROM plat3_closure_work latest WHERE latest.account_id=w.account_id)
         LEFT JOIN plat3_closure_commands c ON c.operation_id=CASE WHEN w.resolution IS NULL THEN w.close_operation_id
              ELSE (SELECT operation_id FROM plat3_closure_commands
                    WHERE termination_id=w.termination_id AND command='ResolveAccountClosure'
                    ORDER BY source_revision DESC LIMIT 1) END
         LEFT JOIN plat3_closure_current_receipts r ON r.operation_id=c.operation_id
         WHERE w.termination_id=$1 AND (w.invalid OR s.invalid)",
    ).bind(termination).fetch_optional(&mut **tx).await?)
}

pub(super) async fn archive_current_projection(
    tx: &mut Transaction<'_, Postgres>,
    account: Uuid,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO plat3_closure_projection_evidence(account_id,epoch,revision,snapshot_sha256,snapshot)
         SELECT account_id,epoch::numeric,revision::numeric,sha256(snapshot),snapshot
         FROM plat3_closure_snapshots WHERE account_id=$1 ON CONFLICT DO NOTHING",
    )
    .bind(account)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub(super) async fn archive_projection(
    tx: &mut Transaction<'_, Postgres>,
    account: Uuid,
    projection: &Projection,
    raw: &[u8],
) -> Result<()> {
    sqlx::query(
        "INSERT INTO plat3_closure_projection_evidence(account_id,epoch,revision,snapshot_sha256,snapshot)
         VALUES($1,$2::text::numeric,$3::text::numeric,sha256($4),$4) ON CONFLICT DO NOTHING",
    )
    .bind(account)
    .bind(&projection.projection_epoch)
    .bind(&projection.projection_revision)
    .bind(raw)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
