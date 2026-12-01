//! A browser redirect identifies a single native attempt across web sessions.
use super::{Authorization, Error, hash};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

pub const CONTINUE: &str = "/oauth/continue";
pub const RESTART: &str = "/oauth/restart";

#[derive(sqlx::FromRow)]
pub(super) struct Attempt {
    pub id: Uuid,
    pub target: Option<String>,
    pub challenge: bool,
    pub live: bool,
    signup_bound: bool,
    signup_account: Option<Uuid>,
}

impl Attempt {
    pub fn permits(&self, account: Option<Uuid>) -> bool {
        !self.signup_bound || account.is_none() || account == self.signup_account
    }
}

pub(super) fn authorization_hash(request: &Authorization) -> Vec<u8> {
    // Hash validated values rather than the query spelling. Parameter order
    // and percent-encoding changes cannot extend the original deadline.
    let fields = [
        request.response_type.as_str(),
        &request.client_id,
        &request.redirect_uri,
        &request.scope,
        &request.state,
        &request.code_challenge,
        &request.code_challenge_method,
    ];
    hash(&serde_json::json!(fields).to_string())
}

pub(super) async fn start(
    pool: &PgPool,
    digest: &[u8],
    target: &str,
    challenge: bool,
    deadline: Option<i64>,
) -> Result<Attempt, Error> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO oauth_browser_attempts(request_hash,target,challenge,expires_at)
         VALUES($1,$2,$3,LEAST(clock_timestamp()+interval '120 seconds',to_timestamp($4)))
         ON CONFLICT(request_hash) DO NOTHING",
    )
    .bind(digest)
    .bind(target)
    .bind(challenge)
    .bind(deadline)
    .execute(&mut *tx)
    .await?;
    let attempt = by_hash(&mut *tx, digest).await?.ok_or(Error::Unavailable)?;
    tx.commit().await?;
    Ok(attempt)
}

pub(super) async fn by_hash<'a>(
    db: impl sqlx::Executor<'a, Database = Postgres>,
    digest: &[u8],
) -> Result<Option<Attempt>, Error> {
    Ok(sqlx::query_as(
        "SELECT id,target,challenge,expires_at>clock_timestamp() AND finished_at IS NULL AS live,
                signup_bound,signup_account
         FROM oauth_browser_attempts WHERE request_hash=$1",
    )
    .bind(digest)
    .fetch_optional(db)
    .await?)
}

pub(super) async fn load(pool: &PgPool, id: Uuid) -> Result<Option<Attempt>, Error> {
    Ok(sqlx::query_as(
        "SELECT id,target,challenge,expires_at>clock_timestamp() AND finished_at IS NULL AS live,
                signup_bound,signup_account
         FROM oauth_browser_attempts WHERE id=$1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?)
}

pub(super) async fn finish(
    tx: &mut Transaction<'_, Postgres>,
    digest: &[u8],
    account: Uuid,
) -> Result<(), Error> {
    let changed = sqlx::query(
        "UPDATE oauth_browser_attempts SET finished_at=clock_timestamp(), target=NULL
         WHERE request_hash=$1 AND finished_at IS NULL AND expires_at>clock_timestamp()
           AND (NOT signup_bound OR signup_account=$2)",
    )
    .bind(digest)
    .bind(account)
    .execute(&mut **tx)
    .await?;
    if changed.rows_affected() != 1 {
        return Err(Error::BrowserAttemptExpired);
    }
    Ok(())
}

/// Bind only new-account signup to its explicit authorization attempt, inside
/// the transaction that creates the account and enqueues verification mail.
pub async fn bind_signup(
    tx: &mut Transaction<'_, Postgres>,
    id: Option<Uuid>,
    account: Uuid,
) -> Result<(), sqlx::Error> {
    if let Some(id) = id {
        sqlx::query(
            "UPDATE oauth_browser_attempts SET signup_account=$2,signup_bound=true WHERE id=$1
             AND NOT challenge AND NOT signup_bound AND finished_at IS NULL",
        )
        .bind(id)
        .bind(account)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

pub async fn for_signup(
    db: &mut PgConnection,
    account: Uuid,
) -> Result<Option<(Uuid, bool)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, expires_at>clock_timestamp() AND finished_at IS NULL
         FROM oauth_browser_attempts WHERE signup_account=$1",
    )
    .bind(account)
    .fetch_optional(db)
    .await
}

pub(super) async fn prune(db: &mut PgConnection, batch: i64) -> Result<u64, Error> {
    let cleaned = sqlx::query(
        "UPDATE oauth_browser_attempts SET target=NULL WHERE id IN (
             SELECT id FROM oauth_browser_attempts
             WHERE expires_at<=clock_timestamp() AND target IS NOT NULL
             ORDER BY expires_at,id LIMIT $1 FOR UPDATE SKIP LOCKED
         )",
    )
    .bind(batch)
    .execute(db)
    .await?;
    Ok(cleaned.rows_affected())
}
