//! Owner-scoped history for confirmed Platform sanctions.
use super::{Action, Appeals, Error, Status};
use crate::sanctions::valid_id;
use sqlx::{PgConnection, PgPool};
use time::OffsetDateTime;
use uuid::Uuid;

pub(super) const PAGE_SIZE: i64 = 20;
pub(super) const LAST_PAGE: u32 = 10_000;

#[derive(Debug, sqlx::FromRow)]
pub(super) struct Sanction {
    pub id: Uuid,
    pub category: String,
    pub state: String,
    pub public_reason: String,
    pub effective_at: OffsetDateTime,
    pub expires_at: Option<OffsetDateTime>,
    pub acknowledged_at: Option<OffsetDateTime>,
    pub appeal_status: String,
    pub message: Option<String>,
    pub outcome: Option<String>,
    pub version: i64,
}

const HISTORY: &str = "
    WITH decisions AS (
        SELECT id, account_id, category, status, public_reason, effective_at, expires_at,
               acknowledged_at, lock_version, created_at
        FROM sanctions
        WHERE account_id = $1 AND ($2::uuid IS NULL OR id = $2)
          AND status <> 'pending' AND (expires_at IS NOT NULL OR approved_by IS NOT NULL)
        UNION ALL
        SELECT id, account_id, profile, CASE WHEN revoked THEN 'revoked' ELSE 'active' END,
               public_reason, to_timestamp(effective_at_ms / 1000.0),
               to_timestamp(expires_at_ms / 1000.0), NULL, revision, created_at
        FROM support_enforcement_decisions
        WHERE account_id = $1 AND ($2::uuid IS NULL OR id = $2)
          AND NOT EXISTS (SELECT 1 FROM sanctions WHERE id = support_enforcement_decisions.id)
        UNION ALL
        SELECT a.sanction_id, a.owner_id, CASE d.kind WHEN 1 THEN 'MUTE' WHEN 2 THEN 'JAIL' END,
               CASE WHEN d.revoked THEN 'revoked' ELSE 'active' END, d.reason_text,
               to_timestamp(d.starts_at_ms / 1000.0), to_timestamp(d.ends_at_ms / 1000.0),
               NULL, d.decision_revision, a.created_at
        FROM support_appeal_workflows a
        JOIN LATERAL (
            SELECT account_id, kind, revoked, reason_text, starts_at_ms, ends_at_ms, decision_revision
            FROM support_sanction_export_revisions
            WHERE sanction_stream_id = a.sanction_id ORDER BY decision_revision DESC LIMIT 1
        ) d ON d.account_id = a.owner_id AND d.kind IN (1, 2)
        WHERE a.owner_id = $1 AND ($2::uuid IS NULL OR a.sanction_id = $2)
          AND NOT a.typed_enforcement
          AND NOT EXISTS (SELECT 1 FROM sanctions WHERE id = a.sanction_id)
          AND NOT EXISTS (SELECT 1 FROM support_enforcement_decisions WHERE id = a.sanction_id)
    )
    SELECT s.id, s.category, s.public_reason, s.effective_at, s.expires_at,
        CASE
            WHEN s.status = 'active' AND s.effective_at > statement_timestamp() THEN 'scheduled'
            WHEN s.status = 'active' AND s.expires_at <= statement_timestamp() THEN 'expired'
            ELSE s.status
        END AS state,
        COALESCE(a.acknowledged_at, s.acknowledged_at) AS acknowledged_at,
        COALESCE(a.status, 'none') AS appeal_status, a.message, a.outcome,
        s.lock_version + (COALESCE(a.version, 1) - 1) AS version
    FROM decisions s
    LEFT JOIN support_appeal_workflows a ON a.sanction_id = s.id AND a.owner_id = s.account_id
    ORDER BY s.created_at DESC, s.id DESC LIMIT $3 OFFSET $4";

impl Sanction {
    pub fn can_appeal(&self) -> bool {
        Status::parse(&self.appeal_status).is_ok_and(Status::can_submit)
    }
}

pub(super) async fn history(pool: &PgPool, owner: Uuid, page: u32) -> Result<Vec<Sanction>, Error> {
    if !(1..=LAST_PAGE).contains(&page) {
        return Err(Error::Invalid);
    }
    let mut tx = pool.begin().await?;
    oteryn_db::mutation_budget(&mut tx).await?;
    require_account(&mut tx, owner).await?;
    let history = sqlx::query_as(HISTORY)
        .bind(owner)
        .bind(None::<Uuid>)
        .bind(PAGE_SIZE + 1)
        .bind(i64::from(page - 1) * PAGE_SIZE)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(history)
}

pub(super) async fn detail(pool: &PgPool, owner: Uuid, id: Uuid) -> Result<Sanction, Error> {
    valid_id(id).map_err(|_| Error::Invalid)?;
    let mut tx = pool.begin().await?;
    oteryn_db::mutation_budget(&mut tx).await?;
    require_account(&mut tx, owner).await?;
    let sanction = sqlx::query_as(HISTORY)
        .bind(owner)
        .bind(id)
        .bind(1_i64)
        .bind(0_i64)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::NotFound)?;
    tx.commit().await?;
    Ok(sanction)
}

pub(super) enum PlayerAction<'a> {
    Acknowledge,
    Appeal(&'a str),
}

pub(super) async fn change(
    pool: &PgPool,
    owner: Uuid,
    id: Uuid,
    expected: i64,
    action: PlayerAction<'_>,
) -> Result<(), Error> {
    valid_id(id).map_err(|_| Error::Invalid)?;
    if expected < 1 {
        return Err(Error::Invalid);
    }
    let mut tx = pool.begin().await?;
    oteryn_db::mutation_budget(&mut tx).await?;
    // Use the same account, sanction, workflow lock order as staff enforcement.
    require_account(&mut tx, owner).await?;
    let account_decision: Option<(i64, Option<OffsetDateTime>)> = sqlx::query_as(
        "SELECT lock_version, acknowledged_at FROM sanctions
         WHERE id = $1 AND account_id = $2 AND status <> 'pending'
           AND (expires_at IS NOT NULL OR approved_by IS NOT NULL) FOR UPDATE",
    )
    .bind(id)
    .bind(owner)
    .fetch_optional(&mut *tx)
    .await?;
    let typed_revision: Option<i64> = if account_decision.is_none() {
        sqlx::query_scalar(
            "SELECT revision FROM support_enforcement_decisions
             WHERE id = $1 AND account_id = $2
               AND NOT EXISTS (SELECT 1 FROM sanctions WHERE id = $1) FOR UPDATE",
        )
        .bind(id)
        .bind(owner)
        .fetch_optional(&mut *tx)
        .await?
    } else {
        None
    };
    let acknowledged_at = account_decision.and_then(|(_, acknowledged_at)| acknowledged_at);
    if account_decision.is_some() || typed_revision.is_some() {
        // Initialize historical decisions with their authoritative workflow kind.
        sqlx::query(
            "INSERT INTO support_appeal_workflows (sanction_id, owner_id, acknowledged_at, typed_enforcement)
             VALUES ($1, $2, $3, $4) ON CONFLICT (sanction_id) DO NOTHING",
        )
        .bind(id)
        .bind(owner)
        .bind(acknowledged_at)
        .bind(typed_revision.is_some())
        .execute(&mut *tx)
        .await?;
    }
    let (workflow_version, workflow_acknowledged): (i64, bool) = sqlx::query_as(
        "SELECT version, acknowledged FROM support_appeal_workflows
         WHERE sanction_id = $1 AND owner_id = $2 AND typed_enforcement = $3 FOR UPDATE",
    )
    .bind(id)
    .bind(owner)
    .bind(typed_revision.is_some())
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Error::NotFound)?;
    let sanction_version = if let Some(version) = account_decision
        .map(|(version, _)| version)
        .or(typed_revision)
    {
        version
    } else {
        // Export-only rows are supported through an existing owner workflow.
        // Check the latest export under the account and workflow locks.
        sqlx::query_scalar(
            "SELECT decision_revision FROM (
                 SELECT account_id, kind, decision_revision
                 FROM support_sanction_export_revisions WHERE sanction_stream_id = $1
                 ORDER BY decision_revision DESC LIMIT 1
             ) d WHERE d.account_id = $2 AND d.kind IN (1, 2)
               AND NOT EXISTS (SELECT 1 FROM support_enforcement_decisions WHERE id = $1)
               AND NOT EXISTS (SELECT 1 FROM sanctions WHERE id = $1)",
        )
        .bind(id)
        .bind(owner)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::NotFound)?
    };
    if matches!(action, PlayerAction::Acknowledge)
        && (workflow_acknowledged || acknowledged_at.is_some())
    {
        tx.rollback().await?;
        return Ok(());
    }
    if sanction_version.checked_add(workflow_version - 1) != Some(expected) {
        return Err(Error::Conflict);
    }
    Appeals { enabled: true }
        .change(
            &mut tx,
            owner,
            id,
            workflow_version,
            match action {
                PlayerAction::Acknowledge => Action::Acknowledge,
                PlayerAction::Appeal(message) => Action::Submit(message),
            },
        )
        .await?;
    tx.commit().await?;
    Ok(())
}

async fn require_account(db: &mut PgConnection, owner: Uuid) -> Result<(), Error> {
    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1 FOR SHARE")
            .bind(owner)
            .fetch_optional(db)
            .await?;
    if matches!(status.as_deref(), Some("active" | "suspended")) {
        Ok(())
    } else {
        Err(Error::NotFound)
    }
}

#[cfg(test)]
mod tests;
