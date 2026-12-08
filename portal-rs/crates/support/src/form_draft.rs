use oteryn_web::session::BrowserSession;
use serde::Serialize;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

/// Store a validated, domain-bounded support form in its existing session
/// slot. Individual support forms can exceed the generic session setter's
/// JSON size limit, especially with Unicode or JSON-escaped characters.
pub(crate) async fn save(
    pool: &PgPool,
    session: &BrowserSession,
    account: Uuid,
    key: &str,
    draft: impl Serialize,
) -> Result<(), sqlx::Error> {
    let mut tx = begin(pool, account).await?;
    let updated = sqlx::query(
        "UPDATE web_sessions SET data=jsonb_set(data,ARRAY[$3],$4),updated_at=now()
         WHERE id_hash=$1 AND account_id=$2
           AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()",
    )
    .bind(session.identity_hash().await)
    .bind(account)
    .bind(key)
    .bind(sqlx::types::Json(draft))
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() != 1 {
        return Err(sqlx::Error::RowNotFound);
    }
    commit(tx, session).await
}

/// Clear only the draft for the submission that just succeeded.
pub(crate) async fn clear(
    pool: &PgPool,
    session: &BrowserSession,
    account: Uuid,
    key: &str,
    request_key_path: &[&str],
    request_key: &str,
) -> Result<(), sqlx::Error> {
    let mut tx = begin(pool, account).await?;
    sqlx::query(
        "UPDATE web_sessions SET data=data-$3::text
         WHERE id_hash=$1 AND account_id=$2 AND (data -> $3::text) #>> $4 = $5",
    )
    .bind(session.identity_hash().await)
    .bind(account)
    .bind(key)
    .bind(request_key_path)
    .bind(request_key)
    .execute(&mut *tx)
    .await?;
    commit(tx, session).await
}

async fn begin(pool: &PgPool, account: Uuid) -> Result<Transaction<'_, Postgres>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    // Account changes can revoke sessions, so acquire the account lock first.
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR SHARE")
        .bind(account)
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

async fn commit(
    mut tx: Transaction<'_, Postgres>,
    session: &BrowserSession,
) -> Result<(), sqlx::Error> {
    if !session.live_in(&mut tx).await? {
        return Err(sqlx::Error::RowNotFound);
    }
    tx.commit().await
}
