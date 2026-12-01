use oteryn_web::session::BrowserSession;
use sqlx::PgConnection;
use time::OffsetDateTime;
use uuid::Uuid;

/// Authorize the exact browser session after the mutation's resource waits.
/// The caller already holds the account lock. Keep the session locked through
/// commit so logout and rotation serialize with the authorized mutation.
pub(crate) async fn authorize_commit(
    tx: &mut PgConnection,
    session: &BrowserSession,
    owner: Uuid,
) -> Result<bool, sqlx::Error> {
    oteryn_db::mutation_budget(tx).await?;
    // Sessions predating the proof column can still authorize on the initial
    // account generation. A security-generation bump invalidates them.
    let expiry: Option<OffsetDateTime> = sqlx::query_scalar(
        "WITH locked AS MATERIALIZED (
            SELECT least(s.idle_expires_at, s.absolute_expires_at) AS expiry
            FROM web_sessions s JOIN accounts a ON a.id = s.account_id
            WHERE s.id_hash = $1 AND s.account_id = $2
              AND COALESCE(s.authorization_generation, 1) = a.native_security_generation
            FOR SHARE OF s
         )
         SELECT expiry FROM locked WHERE expiry > clock_timestamp()",
    )
    .bind(session.identity_hash().await)
    .bind(owner)
    .fetch_optional(&mut *tx)
    .await?;
    match expiry {
        Some(expiry) => oteryn_db::transaction::arm_commit(tx, Some(expiry)).await,
        None => Ok(false),
    }
}
