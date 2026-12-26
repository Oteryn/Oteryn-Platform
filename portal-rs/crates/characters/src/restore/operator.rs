//! Host operator workflow for the local Platform restore queue.
use crate::services::{self, Services, operator::allowed};
use serde::Serialize;
use serde_json::json;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

pub const MAX_PAGE_SIZE: i64 = 100;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("restore queue operator workflow is disabled")]
    Disabled,
    #[error("restore queue access denied")]
    Denied,
    #[error("invalid restore queue request")]
    BadInput,
    #[error("restore queue review is stale or unavailable")]
    StaleReview,
    #[error("no authoritative evidence to release this hold")]
    MissingEvidence,
    #[error("release evidence is available for this review")]
    ReleaseEvidenceAvailable,
    #[error("restore queue unavailable")]
    Unavailable,
}

impl From<sqlx::Error> for Error {
    fn from(_: sqlx::Error) -> Self {
        Self::Unavailable
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Retain,
    Resolve,
}

impl Decision {
    fn key(self) -> &'static str {
        match self {
            Self::Retain => "retain",
            Self::Resolve => "resolve",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recorded {
    Applied,
    Replay,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Review {
    pub id: i64,
    pub event_id: Option<Uuid>,
    pub operation_id: Option<Uuid>,
    pub reason: String,
    pub version: String,
    pub releasable: bool,
    pub retained: bool,
    pub evidence_receipt_id: Option<i64>,
}

#[derive(Debug)]
pub struct Operator {
    pool: PgPool,
    enabled: bool,
    services: Services,
}

impl Operator {
    pub fn new(pool: PgPool, enabled: bool) -> Self {
        let services = Services::new(pool.clone(), services::configured());
        Self {
            pool,
            enabled,
            services,
        }
    }

    pub async fn inspect(&self, actor: Uuid, after: i64, limit: i64) -> Result<Vec<Review>, Error> {
        self.enabled()?;
        if after < 0 || !(1..=MAX_PAGE_SIZE).contains(&limit) {
            return Err(Error::BadInput);
        }
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await?;
        authorize(&mut tx, actor).await?;
        let rows = reviews(
            &mut tx,
            after,
            i64::MAX,
            limit,
            self.services.settings.wallet_enabled,
        )
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    pub async fn record(
        &self,
        actor: Uuid,
        id: i64,
        version: &str,
        decision: Decision,
    ) -> Result<Recorded, Error> {
        self.enabled()?;
        if id < 1
            || version.len() != 64
            || !version
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(Error::BadInput);
        }
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        // Match service receipt order: restore protection, account, then command
        // publication. Retain shared RBAC protection until the audit commits.
        super::storage::lock(&mut tx, true)
            .await
            .map_err(|_| Error::Unavailable)?;
        sqlx::query(
            "SELECT id FROM accounts WHERE id=$1 OR id=(
                SELECT c.account_id FROM character_restore_queue q
                JOIN character_commands c ON c.id=q.operation_id
                WHERE q.id=$2 AND q.reason='character_authority.operation_conflict'
            ) ORDER BY id FOR SHARE",
        )
        .bind(actor)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        sqlx::query("SELECT pg_advisory_xact_lock(22005160000)")
            .execute(&mut *tx)
            .await?;
        sqlx::query("SELECT id FROM character_restore_queue WHERE id=$1 FOR UPDATE")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("SELECT pg_advisory_xact_lock_shared(71010)")
            .execute(&mut *tx)
            .await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        authorize(&mut tx, actor).await?;

        let previous: Option<(Option<Uuid>, String)> = sqlx::query_as(
            "SELECT a.actor,d.decision FROM character_restore_dispositions d
             JOIN audit_log a ON a.id=d.audit_id WHERE d.queue_id=$1 AND d.review_version=$2",
        )
        .bind(id)
        .bind(version)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((recorded_actor, recorded_decision)) = previous {
            return if recorded_actor == Some(actor) && recorded_decision == decision.key() {
                Ok(Recorded::Replay)
            } else {
                Err(Error::StaleReview)
            };
        }
        let review = reviews(
            &mut tx,
            id - 1,
            id,
            1,
            self.services.settings.wallet_enabled,
        )
        .await?
        .pop()
        .filter(|review| review.version == version)
        .ok_or(Error::StaleReview)?;
        match (decision, review.releasable) {
            (Decision::Resolve, false) => return Err(Error::MissingEvidence),
            (Decision::Retain, true) => return Err(Error::ReleaseEvidenceAvailable),
            _ => {}
        }
        let mut financial_state = None;
        if decision == Decision::Resolve {
            if let Some(receipt_id) = review.evidence_receipt_id {
                // The review proved this replacement under the restore and issuance
                // fences. Use its outcome and the original settlement key.
                let placement: Option<(Uuid, String, String)> = sqlx::query_as(
                    "SELECT c.id,c.command,r.receipt_json FROM character_restore_receipts r
                     JOIN character_commands c ON c.id=r.operation_id
                     JOIN character_placement_orders o ON o.operation_id=c.id
                     WHERE r.id=$1",
                )
                .bind(receipt_id)
                .fetch_optional(&mut *tx)
                .await?;
                if let Some((operation, command, receipt)) = placement {
                    let command = crate::commands::services::OptionalCommand::from_wire(&command)
                        .ok_or(Error::MissingEvidence)?;
                    financial_state = Some(
                        self.services
                            .reconcile_placement_conflict(&mut tx, operation, command, &receipt)
                            .await
                            .map_err(|_| Error::Unavailable)?,
                    );
                }
                sqlx::query("UPDATE character_service_orders o
                    SET namelock_claim=CASE WHEN r.receipt_json::jsonb->>'outcome'='COMMITTED'
                        THEN 'consumed' ELSE 'released' END
                    FROM character_restore_receipts r
                    WHERE r.id=$1 AND r.operation_id=o.operation_id AND o.namelock_stream_id IS NOT NULL")
                    .bind(receipt_id).execute(&mut *tx).await?;
                let renamed: Option<(Uuid, String)> = sqlx::query_as(
                    "SELECT o.character_id,r.receipt_json::jsonb->>'name'
                     FROM character_service_orders o
                     JOIN character_restore_receipts r USING (operation_id)
                     WHERE r.id=$1 AND r.receipt_json::jsonb->>'command'=$2
                       AND r.receipt_json::jsonb->>'outcome'='COMMITTED'",
                )
                .bind(receipt_id)
                .bind(crate::commands::services::RENAME)
                .fetch_optional(&mut *tx)
                .await?;
                if let Some((character, name)) = renamed {
                    crate::services::namelock::renamed(&mut tx, character, &name)
                        .await
                        .map_err(|_| Error::Unavailable)?;
                }
                let reserved: Option<(Uuid, Uuid, Uuid, Uuid, bool)> = sqlx::query_as(
                    "SELECT o.operation_id,o.account_id,o.settlement_id,o.reservation_id,
                            r.receipt_json::jsonb->>'outcome'='COMMITTED'
                     FROM character_service_orders o
                     JOIN character_restore_receipts r ON r.operation_id=o.operation_id
                     WHERE r.id=$1 AND o.financial_state='RESERVED' FOR UPDATE OF o",
                )
                .bind(receipt_id)
                .fetch_optional(&mut *tx)
                .await?;
                if let Some((operation, payer, settlement, reservation, capture)) = reserved {
                    let state = self
                        .services
                        .reconcile_reserved_in(&mut tx, settlement, payer, reservation, capture)
                        .await
                        .map_err(|_| Error::Unavailable)?;
                    sqlx::query("UPDATE character_service_orders SET financial_state=$2,updated_at=now() WHERE operation_id=$1")
                        .bind(operation).bind(state).execute(&mut *tx).await?;
                    financial_state = Some(state);
                }
            }
            sqlx::query(
                "UPDATE character_restore_queue SET resolved_at=clock_timestamp() WHERE id=$1",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
        }
        let audit: Uuid = sqlx::query_scalar(
            "INSERT INTO audit_log (actor,action,target,before,after,request_id)
             VALUES ($1,'character.restore_queue.disposition',$2,$3,$4,$5) RETURNING id",
        )
        .bind(actor)
        .bind(format!("character_restore_queue:{id}"))
        .bind(json!({
            "review_version": version,
            "reason": review.reason,
            "restore_event_id": review.event_id,
            "operation_id": review.operation_id,
            "release_evidence": review.releasable,
            "evidence_receipt_id": review.evidence_receipt_id,
        }))
        .bind(match financial_state {
            Some(state) => json!({"decision": decision.key(), "financial_state": state}),
            None => json!({"decision": decision.key()}),
        })
        .bind(Uuid::now_v7())
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO character_restore_dispositions (queue_id,review_version,decision,audit_id)
             VALUES ($1,$2,$3,$4)",
        )
        .bind(id)
        .bind(version)
        .bind(decision.key())
        .bind(audit)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Recorded::Applied)
    }

    fn enabled(&self) -> Result<(), Error> {
        if self.enabled {
            Ok(())
        } else {
            Err(Error::Disabled)
        }
    }
}

async fn authorize(db: &mut PgConnection, actor: Uuid) -> Result<(), Error> {
    if allowed(db, actor).await? {
        Ok(())
    } else {
        Err(Error::Denied)
    }
}

async fn reviews(
    db: &mut PgConnection,
    after: i64,
    through: i64,
    limit: i64,
    wallet_enabled: bool,
) -> Result<Vec<Review>, Error> {
    // A completed restore proves exchange recovery for that event. A service
    // conflict requires the current receipt's restore chain to cover the conflict.
    // A paid hold also needs its original, active Wallet reservation. A
    // placement restore can supersede a replacement awaiting staff review,
    // so its conflict may predate the latest superseded receipt.
    Ok(sqlx::query_as(
        "WITH page AS MATERIALIZED (
             SELECT * FROM character_restore_queue
             WHERE resolved_at IS NULL AND id>$1 AND id<=$2 ORDER BY id LIMIT $3
         ), latest AS (
             SELECT max(new_recovery_generation) AS generation FROM character_restore_notices
         ), evidence AS (
             SELECT q.id, q.restore_event_id AS event_id, q.operation_id, q.reason,
                    q.review_revision, n.acknowledged_at, c.updated_at AS command_updated_at,
                    r.id AS receipt_id,
                    CASE WHEN q.operation_id IS NOT NULL THEN latest.generation END AS generation,
                    CASE
                        WHEN q.reason IN ('character_authority.restore_notice_exchange_unavailable',
                                          'character_authority.restore_notice_store_exchange_unavailable')
                          AND q.operation_id IS NULL AND n.acknowledged_at IS NOT NULL THEN true
                        WHEN q.reason='character_authority.operation_conflict'
                          AND c.state='TERMINAL' AND c.receipt_json=r.receipt_json
                          AND r.recovery_generation>=latest.generation
                          AND (
                              (o.credit_from IS NULL AND o.credit_used_by IS NULL AND (
                                  (o.financial_state='FREE' AND o.reservation_id IS NULL
                                   -- Only a committed rename takes the claim. A refusal releases its own.
                                   -- Reads the claim as JSON: reviews also run before its migration.
                                   AND (CASE WHEN r.receipt_json IS JSON OBJECT
                                        THEN r.receipt_json::jsonb->>'outcome'='REJECTED' ELSE false END
                                   OR NOT EXISTS (
                                       SELECT FROM character_service_orders other
                                       WHERE other.character_id=o.character_id
                                         AND other.operation_id<>o.operation_id
                                         AND to_jsonb(other)->>'namelock_stream_id'=to_jsonb(o)->>'namelock_stream_id'
                                         AND to_jsonb(other)->>'namelock_claim' IN ('pending','consumed')
                                   )))
                                  OR ($4 AND c.command='RenameCharacter' AND o.financial_state='RESERVED'
                                      AND w.account_id=o.account_id AND w.amount=o.amount
                                      AND w.status='active' AND w.consumed=0)
                              ))
                              OR (p.operation_id IS NOT NULL AND (
                                  p.reservation_id IS NULL
                                  OR p.state IN ('REFUSED','COMPENSATED')
                                  OR ($4 AND (
                                      p.state='COMMITTED'
                                      OR (p.state IN ('PENDING','RECONCILE') AND pw.account_id=c.account_id
                                          AND pw.amount=p.amount AND pw.status='active' AND pw.consumed=0)
                                  ))
                              ))
                          )
                          AND CASE WHEN r.receipt_json IS JSON OBJECT
                              THEN r.receipt_json::jsonb->>'result_code'<>'CHAR_CMD_OPERATION_CONFLICT'
                                AND r.receipt_json::jsonb->>'outcome' IN ('COMMITTED','REJECTED')
                                AND r.receipt_json::jsonb->>'operation_id'=q.operation_id::text
                              ELSE false END
                          AND EXISTS (
                              WITH RECURSIVE lineage AS (
                                  SELECT r.id AS predecessor_id, r.recovery_generation AS predecessor_generation,
                                         r.id AS replacement_id, r.recovery_generation AS replacement_generation
                                  UNION
                                  SELECT sp.id, sp.recovery_generation, l.predecessor_id, l.predecessor_generation
                                  FROM lineage l
                                  JOIN character_restore_reopens x ON x.operation_id=q.operation_id
                                    AND x.new_receipt_id=l.predecessor_id
                                  JOIN character_restore_receipts sp ON sp.id=x.superseded_receipt_id
                                    AND sp.operation_id=q.operation_id AND sp.superseded_at IS NOT NULL
                                    AND sp.id<l.predecessor_id
                              )
                              -- Conflict evidence may be archived while a reopen is pending.
                              SELECT 1 FROM lineage l
                              JOIN character_restore_receipts prior ON prior.operation_id=q.operation_id
                                AND ((prior.id>=l.predecessor_id AND prior.id<l.replacement_id)
                                     OR (p.operation_id IS NOT NULL AND prior.id<r.id))
                                AND prior.superseded_at IS NOT NULL
                              WHERE l.predecessor_id<l.replacement_id
                                AND prior.recovery_generation<l.replacement_generation
                                AND prior.recovery_generation<r.recovery_generation
                                AND CASE WHEN prior.receipt_json IS JSON OBJECT
                                    THEN prior.receipt_json::jsonb->>'result_code'='CHAR_CMD_OPERATION_CONFLICT'
                                      AND prior.receipt_json::jsonb->>'operation_id'=q.operation_id::text
                                    ELSE false END
                          ) THEN true
                        ELSE false
                    END AS releasable
             FROM page q CROSS JOIN latest
             LEFT JOIN character_restore_notices n ON n.restore_event_id=q.restore_event_id
             LEFT JOIN character_commands c ON c.id=q.operation_id
             LEFT JOIN character_service_orders o ON o.operation_id=q.operation_id
             LEFT JOIN wallet_reservations w ON w.id=o.reservation_id
             LEFT JOIN character_placement_orders p ON p.operation_id=c.id
             LEFT JOIN wallet_reservations pw ON pw.id=p.reservation_id
             LEFT JOIN character_restore_receipts r ON r.operation_id=q.operation_id AND r.superseded_at IS NULL
         ), versions AS (
             SELECT *, encode(sha256(convert_to(jsonb_build_array(
                 id, event_id, operation_id, reason, review_revision, extract(epoch FROM acknowledged_at),
                 extract(epoch FROM command_updated_at), receipt_id, generation, releasable
             )::text, 'UTF8')), 'hex') AS version FROM evidence
         )
         SELECT v.id,v.event_id,v.operation_id,v.reason,v.version,v.releasable,
                coalesce(d.decision='retain',false) AS retained,
                CASE WHEN v.releasable THEN v.receipt_id END AS evidence_receipt_id
         FROM versions v LEFT JOIN character_restore_dispositions d
           ON d.queue_id=v.id AND d.review_version=v.version ORDER BY v.id",
    )
    .bind(after)
    .bind(through)
    .bind(limit)
    .bind(wallet_enabled)
    .fetch_all(db)
    .await?)
}
