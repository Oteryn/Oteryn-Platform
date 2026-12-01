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
    pub character_id: Option<Uuid>,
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
        SELECT s.id, s.category, NULL::uuid AS character_id, s.public_reason, s.status,
               s.effective_at, s.expires_at, s.created_at, s.lock_version,
               s.acknowledged_at
        FROM sanctions s
        WHERE s.account_id = $1 AND ($2::uuid IS NULL OR s.id = $2)
          AND s.status <> 'pending' AND (s.expires_at IS NOT NULL OR s.approved_by IS NOT NULL)
        UNION ALL
        SELECT d.id, lower(d.profile), d.character_id, d.public_reason,
               CASE WHEN d.revoked THEN 'revoked' ELSE 'active' END,
               to_timestamp(d.effective_at_ms::double precision / 1000),
               to_timestamp(d.expires_at_ms::double precision / 1000),
               d.created_at, d.revision, NULL
        FROM support_enforcement_decisions d
        JOIN support_appeal_workflows a ON a.sanction_id = d.id
            AND a.owner_id = d.account_id AND a.typed_enforcement
        WHERE d.account_id = $1 AND ($2::uuid IS NULL OR d.id = $2)
        UNION ALL
        SELECT a.sanction_id, CASE d.kind WHEN 1 THEN 'mute' WHEN 2 THEN 'jail' END,
               d.character_id, d.reason_text, CASE WHEN d.revoked THEN 'revoked' ELSE 'active' END,
               to_timestamp(d.starts_at_ms::double precision / 1000),
               to_timestamp(d.ends_at_ms::double precision / 1000),
               a.created_at, d.decision_revision, NULL
        FROM support_appeal_workflows a
        JOIN LATERAL (
            SELECT account_id, character_id, kind, revoked, reason_text, starts_at_ms,
                   ends_at_ms, decision_revision
            FROM support_sanction_export_revisions
            WHERE sanction_stream_id = a.sanction_id
            ORDER BY decision_revision DESC LIMIT 1
        ) d ON d.account_id = a.owner_id AND d.kind IN (1, 2)
        WHERE a.owner_id = $1 AND ($2::uuid IS NULL OR a.sanction_id = $2)
          AND NOT a.typed_enforcement
          AND NOT EXISTS (SELECT 1 FROM sanctions s WHERE s.id = a.sanction_id)
          AND NOT EXISTS (SELECT 1 FROM support_enforcement_decisions t WHERE t.id = a.sanction_id)
    )
    SELECT d.id, d.category, d.character_id, d.public_reason, d.effective_at, d.expires_at,
        CASE
            WHEN d.status = 'active' AND d.effective_at > statement_timestamp() THEN 'scheduled'
            WHEN d.status = 'active' AND d.expires_at <= statement_timestamp() THEN 'expired'
            ELSE d.status
        END AS state,
        COALESCE(a.acknowledged_at, d.acknowledged_at) AS acknowledged_at,
        COALESCE(a.status, 'none') AS appeal_status, a.message, a.outcome,
        d.lock_version + (COALESCE(a.version, 1) - 1) AS version
    FROM decisions d
    LEFT JOIN support_appeal_workflows a ON a.sanction_id = d.id AND a.owner_id = $1
    ORDER BY d.created_at DESC, d.id DESC LIMIT $3 OFFSET $4";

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
    let sanction = load_detail(&mut tx, owner, id).await?;
    tx.commit().await?;
    Ok(sanction)
}

async fn load_detail(db: &mut PgConnection, owner: Uuid, id: Uuid) -> Result<Sanction, Error> {
    sqlx::query_as(HISTORY)
        .bind(owner)
        .bind(id)
        .bind(1_i64)
        .bind(0_i64)
        .fetch_optional(db)
        .await?
        .ok_or(Error::NotFound)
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
    let admission: Option<(Option<OffsetDateTime>,)> = sqlx::query_as(
        "SELECT acknowledged_at FROM sanctions
         WHERE id = $1 AND account_id = $2 AND status <> 'pending'
           AND (expires_at IS NOT NULL OR approved_by IS NOT NULL) FOR UPDATE",
    )
    .bind(id)
    .bind(owner)
    .fetch_optional(&mut *tx)
    .await?;
    let typed = if let Some((acknowledged_at,)) = admission {
        // Older admission decisions can exist without a workflow.
        sqlx::query(
            "INSERT INTO support_appeal_workflows (sanction_id, owner_id, acknowledged_at)
             VALUES ($1, $2, $3) ON CONFLICT (sanction_id) DO NOTHING",
        )
        .bind(id)
        .bind(owner)
        .bind(acknowledged_at)
        .execute(&mut *tx)
        .await?;
        false
    } else {
        sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM support_enforcement_decisions
             WHERE id = $1 AND account_id = $2 FOR UPDATE",
        )
        .bind(id)
        .bind(owner)
        .fetch_optional(&mut *tx)
        .await?
        .is_some()
    };
    let workflow_version: i64 = sqlx::query_scalar(
        "SELECT version FROM support_appeal_workflows
         WHERE sanction_id = $1 AND owner_id = $2 AND typed_enforcement = $3 FOR UPDATE",
    )
    .bind(id)
    .bind(owner)
    .bind(typed)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Error::NotFound)?;
    if admission.is_none() && !typed {
        // Match staff's workflow-before-publication order. Export writers can
        // advance the displayed revision without touching the appeal row.
        sqlx::query(
            "SELECT position FROM support_sanction_export_counter WHERE singleton FOR UPDATE",
        )
        .execute(&mut *tx)
        .await?;
    }
    let shown = load_detail(&mut tx, owner, id).await?;
    if matches!(action, PlayerAction::Acknowledge) && shown.acknowledged_at.is_some() {
        tx.rollback().await?;
        return Ok(());
    }
    if shown.version != expected {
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
