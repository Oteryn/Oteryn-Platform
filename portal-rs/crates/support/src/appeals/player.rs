//! Owner-scoped history for confirmed Platform sanctions and typed decisions.
use super::{Action, Appeals, Error, Status, browser_session_expiry};
use crate::sanctions::valid_id;
use oteryn_web::session::BrowserSession;
use sqlx::{PgConnection, PgPool};
use time::OffsetDateTime;
use uuid::Uuid;

pub(super) const PAGE_SIZE: i64 = 20;
pub(super) const LAST_PAGE: u32 = 10_000;

#[derive(Debug, sqlx::FromRow)]
pub(super) struct Sanction {
    pub id: Uuid,
    pub category: String,
    pub enforcement_profile: Option<String>,
    pub character: Option<Uuid>,
    pub game_outcome: Option<String>,
    pub game_status: Option<String>,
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
               acknowledged_at, lock_version, created_at, false AS typed,
               enforcement_character_id AS character_id, enforcement_profile
        FROM sanctions
        WHERE account_id = $1 AND ($2::uuid IS NULL OR id = $2)
          AND status <> 'pending' AND (expires_at IS NOT NULL OR approved_by IS NOT NULL)
        UNION ALL
        SELECT id, account_id, profile, CASE WHEN revoked THEN 'revoked' ELSE 'active' END,
               public_reason, to_timestamp(effective_at_ms / 1000.0),
               to_timestamp(expires_at_ms / 1000.0), NULL, revision, created_at, true, character_id, profile
        FROM support_enforcement_decisions
        WHERE account_id = $1 AND ($2::uuid IS NULL OR id = $2)
          AND NOT EXISTS (SELECT 1 FROM sanctions WHERE id = support_enforcement_decisions.id)
        UNION ALL
        SELECT a.sanction_id, a.owner_id, CASE d.kind WHEN 1 THEN 'MUTE' WHEN 2 THEN 'JAIL' END,
               CASE WHEN d.revoked THEN 'revoked' ELSE 'active' END, d.reason_text,
               to_timestamp(d.starts_at_ms / 1000.0), to_timestamp(d.ends_at_ms / 1000.0),
               NULL, d.decision_revision, a.created_at, false, d.character_id,
               CASE d.kind WHEN 1 THEN 'MUTE' WHEN 2 THEN 'JAIL' END
        FROM support_appeal_workflows a
        JOIN LATERAL (
            SELECT account_id, character_id, kind, revoked, reason_text, starts_at_ms, ends_at_ms, decision_revision
            FROM support_sanction_export_revisions
            WHERE sanction_stream_id = a.sanction_id ORDER BY decision_revision DESC LIMIT 1
        ) d ON d.account_id = a.owner_id AND d.kind IN (1, 2)
        WHERE a.owner_id = $1 AND ($2::uuid IS NULL OR a.sanction_id = $2)
          AND NOT a.typed_enforcement
          AND NOT EXISTS (SELECT 1 FROM sanctions WHERE id = a.sanction_id)
          AND NOT EXISTS (SELECT 1 FROM support_enforcement_decisions WHERE id = a.sanction_id)
    )
    SELECT s.id, s.category, COALESCE(s.character_id, game.character_id) AS character,
        s.public_reason, s.effective_at, s.expires_at,
        CASE WHEN s.category IN ('MUTE','JAIL') THEN s.category
             ELSE lower(s.enforcement_profile) END AS enforcement_profile,
        CASE WHEN s.enforcement_profile IS NOT NULL THEN
            CASE WHEN s.typed THEN game.receipt_state
                 WHEN game.character_id IS NOT NULL THEN COALESCE(game.receipt_state, 'pending') END
        END AS game_outcome,
        CASE WHEN game.character_id IS NOT NULL THEN COALESCE(game.receipt_state, 'awaiting_receipt') END AS game_status,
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
        AND a.typed_enforcement = s.typed
    LEFT JOIN LATERAL (
        SELECT c.character_id, (
            SELECT lower(r.state) FROM support_enforcement_current_results r
            WHERE r.operation_id = c.operation_id
            ORDER BY r.receipt_revision DESC LIMIT 1
        ) AS receipt_state
        FROM support_enforcement_commands c
        WHERE c.sanction_stream_id = s.id AND c.account_id = s.account_id
          AND (s.character_id IS NULL OR c.character_id = s.character_id)
          AND (s.enforcement_profile IS NULL OR c.profile = s.enforcement_profile)
        ORDER BY c.decision_revision DESC, c.position DESC LIMIT 1
    ) game ON true
    WHERE ($2::uuid IS NULL OR s.id = $2)
      AND (NOT s.typed OR a.sanction_id IS NOT NULL OR NOT EXISTS (
          SELECT 1 FROM support_appeal_workflows WHERE sanction_id = s.id
      ))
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
    session: Option<&BrowserSession>,
) -> Result<(), Error> {
    valid_id(id).map_err(|_| Error::Invalid)?;
    if expected < 1 {
        return Err(Error::Invalid);
    }
    let mut tx = pool.begin().await?;
    oteryn_db::mutation_budget(&mut tx).await?;
    // Use the same account, sanction, workflow lock order as staff enforcement.
    require_account(&mut tx, owner).await?;
    let session_hash = if let Some(session) = session {
        if !session.live_in(&mut tx).await? {
            return Err(Error::SessionRevoked);
        }
        Some(session.identity_hash().await.ok_or(Error::SessionRevoked)?)
    } else {
        None
    };
    oteryn_db::mutation_budget(&mut tx).await?;
    let admission: Option<Option<OffsetDateTime>> = sqlx::query_scalar(
        "SELECT acknowledged_at FROM sanctions
         WHERE id = $1 AND account_id = $2 AND status <> 'pending'
           AND (expires_at IS NOT NULL OR approved_by IS NOT NULL) FOR UPDATE",
    )
    .bind(id)
    .bind(owner)
    .fetch_optional(&mut *tx)
    .await?;
    let typed: Option<Uuid> = if admission.is_none() {
        sqlx::query_scalar(
            "SELECT id FROM support_enforcement_decisions WHERE id = $1 AND account_id = $2
             AND NOT EXISTS (SELECT 1 FROM sanctions WHERE id = $1) FOR UPDATE",
        )
        .bind(id)
        .bind(owner)
        .fetch_optional(&mut *tx)
        .await?
    } else {
        None
    };
    if admission.is_some() || typed.is_some() {
        // Older decisions can exist without an appeal row. Initialize on first write.
        sqlx::query(
            "INSERT INTO support_appeal_workflows
                (sanction_id, owner_id, acknowledged_at, typed_enforcement)
             VALUES ($1, $2, $3, $4) ON CONFLICT (sanction_id) DO NOTHING",
        )
        .bind(id)
        .bind(owner)
        .bind(admission.flatten())
        .bind(typed.is_some())
        .execute(&mut *tx)
        .await?;
    }
    let workflow_version: i64 = sqlx::query_scalar(
        "SELECT version FROM support_appeal_workflows
         WHERE sanction_id = $1 AND owner_id = $2 AND typed_enforcement = $3 FOR UPDATE",
    )
    .bind(id)
    .bind(owner)
    .bind(typed.is_some())
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Error::NotFound)?;
    if admission.is_none() && typed.is_none() {
        // Registered N009 decisions can change outside the appeal workflow.
        // Take the publication fence before checking the latest revision.
        sqlx::query(
            "SELECT position FROM support_sanction_export_counter WHERE singleton FOR UPDATE",
        )
        .execute(&mut *tx)
        .await?;
    }
    let current: Sanction = sqlx::query_as(HISTORY)
        .bind(owner)
        .bind(id)
        .bind(1_i64)
        .bind(0_i64)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::NotFound)?;
    if matches!(action, PlayerAction::Acknowledge) && current.acknowledged_at.is_some() {
        tx.rollback().await?;
        return Ok(());
    }
    if current.version != expected {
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
    if let Some(hash) = session_hash {
        oteryn_db::mutation_budget(&mut tx).await?;
        let expiry = browser_session_expiry(&mut *tx, owner, &hash)
            .await?
            .ok_or(Error::SessionRevoked)?;
        if !oteryn_db::transaction::arm_commit(&mut tx, Some(expiry)).await? {
            return Err(Error::Deadline);
        }
    }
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
pub(super) mod tests;
