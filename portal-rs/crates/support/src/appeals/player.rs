//! Owner-scoped history for confirmed sanctions, including retained character decisions.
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
    pub enforcement_profile: Option<String>,
    pub character_id: Option<Uuid>,
    pub game_outcome: Option<String>,
    pub state: String,
    pub public_reason: String,
    pub effective_at: OffsetDateTime,
    pub expires_at: Option<OffsetDateTime>,
    pub acknowledged_at: Option<OffsetDateTime>,
    pub appeal_status: String,
    pub message: Option<String>,
    pub outcome: Option<String>,
    pub version: i64,
    pub appealable: bool,
}

const HISTORY: &str = concat!(
    "WITH historical AS (", historical_decisions!(), "),
     decisions AS (
        SELECT s.id, s.account_id, s.category, s.enforcement_profile,
            s.enforcement_character_id AS character_id, s.public_reason, s.created_at,
            s.effective_at, s.expires_at, s.acknowledged_at, s.status,
            s.lock_version AS revision, false AS typed, true AS appealable
        FROM sanctions s
        WHERE s.account_id=$1 AND ($2::uuid IS NULL OR s.id=$2)
          AND s.status <> 'pending' AND (s.expires_at IS NOT NULL OR s.approved_by IS NOT NULL)
          AND NOT EXISTS (SELECT 1 FROM support_enforcement_decisions d WHERE d.id=s.id)
        UNION ALL
        SELECT d.id, d.account_id, 'restriction', d.profile, d.character_id, d.public_reason,
            d.created_at, to_timestamp(d.effective_at_ms::double precision / 1000),
            to_timestamp(d.expires_at_ms::double precision / 1000), NULL::timestamptz,
            CASE WHEN d.revoked THEN 'revoked' ELSE 'active' END, d.revision, d.typed,
            NOT d.revoked AND d.effective_at_ms <= extract(epoch FROM statement_timestamp())*1000
                AND d.expires_at_ms > extract(epoch FROM statement_timestamp())*1000
        FROM historical d
     )
     SELECT s.id, s.category, s.public_reason, s.effective_at, s.expires_at,
        lower(s.enforcement_profile) AS enforcement_profile, s.character_id,
        CASE WHEN c.operation_id IS NOT NULL THEN COALESCE(lower(r.state), 'pending') END AS game_outcome,
        CASE
            WHEN s.status = 'active' AND s.effective_at > statement_timestamp() THEN 'scheduled'
            WHEN s.status = 'active' AND s.expires_at <= statement_timestamp() THEN 'expired'
            ELSE s.status
        END AS state,
        COALESCE(a.acknowledged_at, s.acknowledged_at) AS acknowledged_at,
        COALESCE(a.status, 'none') AS appeal_status, a.message, a.outcome,
        s.revision + (COALESCE(a.version, 1) - 1) AS version, s.appealable
     FROM decisions s
     LEFT JOIN support_appeal_workflows a ON a.sanction_id=s.id AND a.owner_id=s.account_id
       AND a.typed_enforcement=s.typed
     LEFT JOIN LATERAL (
        SELECT operation_id FROM support_enforcement_commands
        WHERE sanction_stream_id = s.id AND account_id = s.account_id
          AND character_id = s.character_id AND profile = s.enforcement_profile
        ORDER BY decision_revision DESC, position DESC LIMIT 1
     ) c ON true
     LEFT JOIN LATERAL (
        SELECT state FROM support_enforcement_current_results
        WHERE operation_id = c.operation_id
        ORDER BY receipt_revision DESC LIMIT 1
     ) r ON true
     ORDER BY s.created_at DESC, s.id DESC LIMIT $3 OFFSET $4"
);

impl Sanction {
    pub fn can_appeal(&self) -> bool {
        self.appealable && Status::parse(&self.appeal_status).is_ok_and(Status::can_submit)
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

#[derive(Clone, Copy)]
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
    browser: Option<(&[u8], &oteryn_web::session::SessionMutationDeadline)>,
) -> Result<(), Error> {
    valid_id(id).map_err(|_| Error::Invalid)?;
    if expected < 1 {
        return Err(Error::Invalid);
    }
    let mut tx = match browser {
        Some((_, deadline)) => deadline.begin(pool).await?,
        None => pool.begin().await?,
    };
    oteryn_db::mutation_budget(&mut tx).await?;
    // Use the same account, sanction, workflow lock order as staff enforcement.
    require_account(&mut tx, owner).await?;
    if let Some((hash, _)) = browser {
        super::lock_browser_session(&mut tx, owner, hash).await?;
    }
    let sanction: Option<(i64, Option<OffsetDateTime>)> = sqlx::query_as(
        "SELECT lock_version, acknowledged_at FROM sanctions s
         WHERE id=$1 AND account_id=$2 AND status <> 'pending'
           AND (expires_at IS NOT NULL OR approved_by IS NOT NULL)
           AND NOT EXISTS (SELECT 1 FROM support_enforcement_decisions d WHERE d.id=s.id)
         FOR UPDATE",
    )
    .bind(id)
    .bind(owner)
    .fetch_optional(&mut *tx)
    .await?;
    let historical = sanction.is_none();
    let (sanction_version, acknowledged_at, typed) = match sanction {
        Some((version, at)) => (version, at, false),
        None => {
            let (active, version, typed) = lock_historical_decision(&mut tx, owner, id).await?;
            if matches!(action, PlayerAction::Appeal(_)) && !active {
                return Err(Error::SanctionInactive);
            }
            (version, None, typed)
        }
    };

    // Older decisions can exist without an appeal row. Initialize on the first write.
    initialize_workflow(&mut tx, owner, id, typed, acknowledged_at).await?;
    let (workflow_version, workflow_acknowledged, prior): (i64, bool, String) = sqlx::query_as(
        "SELECT version, acknowledged, status FROM support_appeal_workflows
         WHERE sanction_id=$1 AND owner_id=$2 AND typed_enforcement=$3 FOR UPDATE",
    )
    .bind(id)
    .bind(owner)
    .bind(typed)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Error::NotFound)?;
    if matches!(action, PlayerAction::Acknowledge)
        && (workflow_acknowledged || acknowledged_at.is_some())
    {
        tx.rollback().await?;
        return Ok(());
    }
    if sanction_version.checked_add(workflow_version - 1) != Some(expected) {
        return Err(Error::Conflict);
    }
    let history = Appeals { enabled: true }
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
    if historical && matches!(action, PlayerAction::Appeal(_)) {
        super::audit_submission(
            &mut tx,
            owner,
            id,
            Status::parse(&prior)?,
            workflow_version,
            &history,
        )
        .await?;
    }
    if let Some((hash, _)) = browser {
        super::arm_browser_commit(&mut tx, owner, hash).await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn initialize_workflow(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    owner: Uuid,
    id: Uuid,
    typed: bool,
    acknowledged_at: Option<OffsetDateTime>,
) -> Result<(), Error> {
    sqlx::query(
        "INSERT INTO support_appeal_workflows (sanction_id, owner_id, typed_enforcement, acknowledged_at)
         VALUES ($1, $2, $3, $4) ON CONFLICT (sanction_id) DO NOTHING",
    )
    .bind(id)
    .bind(owner)
    .bind(typed)
    .bind(acknowledged_at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// The caller holds the account lock. Typed decisions have a mutable row;
/// registered N009 decisions use the workflow row and the publication fence.
pub(super) async fn lock_historical_decision(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    owner: Uuid,
    id: Uuid,
) -> Result<(bool, i64, bool), Error> {
    let typed = sqlx::query_as(concat!(
        "WITH locked AS MATERIALIZED (
            SELECT revoked, effective_at_ms, expires_at_ms, revision
            FROM support_enforcement_decisions WHERE id=$1 AND account_id=$2 FOR UPDATE
         ) SELECT (",
        active_character_decision!(),
        "), d.revision, true FROM locked d"
    ))
    .bind(id)
    .bind(owner)
    .fetch_optional(&mut **tx)
    .await?;
    if let Some(typed) = typed {
        return Ok(typed);
    }

    sqlx::query_scalar::<_, Uuid>(
        "SELECT sanction_id FROM support_appeal_workflows
         WHERE sanction_id=$1 AND owner_id=$2 AND NOT typed_enforcement FOR UPDATE",
    )
    .bind(id)
    .bind(owner)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(Error::NotFound)?;
    sqlx::query("SELECT position FROM support_sanction_export_counter WHERE singleton FOR SHARE")
        .fetch_one(&mut **tx)
        .await?;
    sqlx::query_as(concat!(
        "WITH history AS (",
        historical_decisions!(),
        ")
         SELECT (",
        active_character_decision!(),
        "), d.revision, d.typed FROM history d"
    ))
    .bind(owner)
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(Error::NotFound)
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
