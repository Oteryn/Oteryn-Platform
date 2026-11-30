//! Retention for expired password resets and OAuth credentials.
use oteryn_db::outbox::{PgPool, Uuid};

const BATCH: i64 = 1000;

pub(super) async fn prune(pool: &PgPool) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    oteryn_db::mutation_budget(&mut tx).await?;

    // The legacy session-upgrade trigger still consults last_reset_at.
    // Keep the fence while a live session without a proof generation can use it.
    sqlx::query(
        "WITH expired AS (
            SELECT r.ctid FROM account_password_resets r
            WHERE r.expires_at <= statement_timestamp()
              AND r.created_at <= statement_timestamp() - interval '60 seconds'
              AND (r.last_reset_at IS NULL OR r.last_reset_at < coalesce(
                (SELECT min(s.created_at) FROM web_sessions s
                 WHERE s.authorization_generation IS NULL
                   AND s.idle_expires_at > statement_timestamp()
                   AND s.absolute_expires_at > statement_timestamp()), 'infinity'))
            ORDER BY r.expires_at LIMIT $1 FOR UPDATE SKIP LOCKED
         ) DELETE FROM account_password_resets WHERE ctid = ANY(ARRAY(SELECT ctid FROM expired))",
    )
    .bind(BATCH)
    .execute(&mut *tx)
    .await?;

    let codes: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT c.code_hash FROM oauth_authorization_codes c
         WHERE c.expires_at <= statement_timestamp()
           AND NOT EXISTS (SELECT 1 FROM native_login_challenges n WHERE n.code_hash = c.code_hash)
         ORDER BY c.expires_at, c.code_hash LIMIT $1 FOR UPDATE OF c SKIP LOCKED",
    )
    .bind(BATCH)
    .fetch_all(&mut *tx)
    .await?;
    // Recheck the referencing row after acquisition. A challenge publisher
    // can commit between the first snapshot and the code lock.
    sqlx::query(
        "DELETE FROM oauth_authorization_codes c WHERE c.code_hash = ANY($1)
         AND NOT EXISTS (SELECT 1 FROM native_login_challenges n WHERE n.code_hash = c.code_hash)",
    )
    .bind(&codes)
    .execute(&mut *tx)
    .await?;

    let families: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM oauth_token_families WHERE expires_at <= statement_timestamp()
         ORDER BY expires_at, id LIMIT $1 FOR UPDATE SKIP LOCKED",
    )
    .bind(BATCH)
    .fetch_all(&mut *tx)
    .await?;
    // Bound child deletions independently. A partially drained family stays
    // eligible for the next pass.
    sqlx::query(
        "WITH expired AS (
            SELECT ctid FROM oauth_tokens WHERE family_id = ANY($1)
            LIMIT $2 FOR UPDATE SKIP LOCKED
         ) DELETE FROM oauth_tokens WHERE ctid = ANY(ARRAY(SELECT ctid FROM expired))",
    )
    .bind(&families)
    .bind(BATCH)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "DELETE FROM oauth_token_families f WHERE f.id = ANY($1)
         AND NOT EXISTS (SELECT 1 FROM oauth_tokens t WHERE t.family_id = f.id)",
    )
    .bind(&families)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}
