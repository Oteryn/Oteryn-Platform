use oteryn_web::session::BrowserSession;
use serde::Serialize;
use sqlx::PgExecutor;
use uuid::Uuid;

/// Store a validated, domain-bounded support form in its existing session
/// slot. Individual support forms can exceed the generic session setter's
/// JSON size limit, especially with Unicode or JSON-escaped characters.
pub(crate) async fn save<'e>(
    db: impl PgExecutor<'e>,
    session: &BrowserSession,
    account: Uuid,
    key: &str,
    draft: impl Serialize,
) -> Result<(), sqlx::Error> {
    let updated = sqlx::query(
        "UPDATE web_sessions SET data=jsonb_set(data,ARRAY[$3],$4),updated_at=now()
         WHERE id_hash=$1 AND account_id=$2
           AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()",
    )
    .bind(session.identity_hash().await)
    .bind(account)
    .bind(key)
    .bind(sqlx::types::Json(draft))
    .execute(db)
    .await?;
    if updated.rows_affected() != 1 {
        return Err(sqlx::Error::RowNotFound);
    }
    Ok(())
}
