//! PostgreSQL pool and migrations for the Oteryn portal.

use sqlx::{
    Connection, PgConnection, Postgres, Transaction,
    migrate::{Migrate, MigrateError, Migrator},
    pool::PoolConnection,
    postgres::{PgConnectOptions, PgPool, PgPoolOptions},
};
use std::time::Duration;
use tokio::time::Instant;

mod display_name_cutover;

/// Embedded migrations from `portal-rs/migrations`. Use [`migrate`] to apply
/// them with the upgrade guards on an existing database.
pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../../migrations");

/// Creates a lazily connecting pool, so the web process starts without a reachable database.
pub fn lazy_pool(database_url: &str) -> Result<PgPool, sqlx::Error> {
    let options: PgConnectOptions = database_url.parse()?;
    let hold_hours = std::env::var("OTERYN_WALLET_SENSITIVE_HOLD_HOURS")
        .ok()
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(24);
    Ok(PgPoolOptions::new().max_connections(16).connect_lazy_with(
        options.options([("oteryn.wallet_sensitive_hold_hours", hold_hours.to_string())]),
    ))
}

/// Run database work within one acquisition and execution deadline, then
/// finish returning or closing the connection before releasing the caller's
/// admission permit. A timed-out connection is discarded rather than reused.
async fn with_connection_deadline<T, E>(
    pool: &PgPool,
    deadline: Instant,
    work: impl AsyncFnOnce(&mut sqlx::PgConnection) -> Result<T, E>,
) -> Result<T, E>
where
    E: From<sqlx::Error>,
{
    use std::future::{Future, poll_fn};
    use std::task::Poll;
    use tokio::time::{timeout, timeout_at};
    check_deadline(deadline)?;
    let mut connection = timeout_at(deadline, pool.acquire())
        .await
        .map_err(|_| sqlx::Error::PoolTimedOut)??;
    let outcome = {
        let mut work = std::pin::pin!(work(&mut connection));
        // Timeout polls its inner future first. Check before resuming any SQL.
        timeout_at(
            deadline,
            poll_fn(|cx| match check_deadline(deadline) {
                Ok(()) => work.as_mut().poll(cx),
                Err(error) => Poll::Ready(Err(error.into())),
            }),
        )
        .await
    };
    let cleanup = Duration::from_millis(250);
    match outcome {
        Ok(result) if check_deadline(deadline).is_ok() => {
            // SQLx checks the connection and flushes any queued rollback.
            // Dropping this future on a network stall discards the socket.
            let _ = timeout(cleanup, connection.return_to_pool()).await;
            result
        }
        _ => {
            let _ = timeout(cleanup, connection.close()).await;
            Err(sqlx::Error::PoolTimedOut.into())
        }
    }
}

/// Check an absolute request deadline before starting another phase of work.
pub fn check_deadline(deadline: Instant) -> Result<(), sqlx::Error> {
    if Instant::now() >= deadline {
        return Err(sqlx::Error::PoolTimedOut);
    }
    Ok(())
}

/// Bound pooled SQL and its transaction-local timeouts by the original deadline.
pub async fn with_transaction_deadline<T, E>(
    pool: &PgPool,
    deadline: Instant,
    lock_limit: Duration,
    statement_limit: Duration,
    work: impl AsyncFnOnce(&mut Transaction<'_, Postgres>) -> Result<T, E>,
) -> Result<T, E>
where
    E: From<sqlx::Error>,
{
    with_connection_deadline(pool, deadline, async |connection| {
        let mut tx = connection.begin().await?;
        check_deadline(deadline)?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        let millis = |duration: Duration| format!("{}ms", duration.as_millis().max(1));
        sqlx::query(
            "SELECT set_config('lock_timeout', $1, true), set_config('statement_timeout', $2, true),
             CASE WHEN current_setting('server_version_num')::integer >= 170000
             THEN set_config('transaction_timeout', $3, true) END",
        )
        .bind(millis(remaining.min(lock_limit)))
        .bind(millis(remaining.min(statement_limit)))
        .bind(millis(remaining))
        .execute(&mut *tx)
        .await?;
        check_deadline(deadline)?;
        let result = work(&mut tx).await?;
        check_deadline(deadline)?;
        tx.commit().await?;
        Ok(result)
    })
    .await
}

struct MigrationConnection<'a> {
    connection: &'a mut PoolConnection<Postgres>,
    unlocked: bool,
}

impl Drop for MigrationConnection<'_> {
    fn drop(&mut self) {
        if !self.unlocked {
            self.connection.close_on_drop();
        }
    }
}

/// Applies pending migrations.
pub async fn migrate(pool: &PgPool) -> Result<(), MigrateError> {
    let mut retries = 0;
    loop {
        match migrate_once(pool).await {
            Err(MigrateError::ExecuteMigration(sqlx::Error::Database(error), version))
                if retries < 2
                    && matches!(version, 20261202101300 | 20261202101400)
                    && error.code().as_deref() == Some("40P01") =>
            {
                // The failed attempt closed its session and released the lock.
                // Give any waiting legacy migrator time to release its snapshot.
                retries += 1;
                tokio::time::sleep(Duration::from_millis(100 * retries)).await;
            }
            result => return result,
        }
    }
}

async fn migrate_once(pool: &PgPool) -> Result<(), MigrateError> {
    let mut connection = pool.acquire().await?;
    // Closing on failure or cancellation releases the session-level migration lock.
    let mut guard = MigrationConnection {
        connection: &mut connection,
        unlocked: false,
    };
    let connection = &mut **guard.connection;
    // Match SQLx's PostgreSQL lock key and release each statement snapshot
    // between attempts.
    let mut retry = tokio::time::interval(std::time::Duration::from_millis(25));
    loop {
        retry.tick().await;
        if sqlx::query_scalar(
            "SELECT pg_try_advisory_lock(x'3d32ad9e'::int * crc32(convert_to(current_database(), 'UTF8')))",
        )
        .fetch_one(&mut *connection)
        .await?
        {
            break;
        }
    }
    let migrator = Migrator {
        migrations: MIGRATOR.migrations.clone(),
        locking: false,
        ..Migrator::DEFAULT
    };
    connection
        .ensure_migrations_table(&migrator.table_name)
        .await?;
    if let Some(version) = connection.dirty_version(&migrator.table_name).await? {
        return Err(MigrateError::Dirty(version));
    }
    let applied = connection
        .list_applied_migrations(&migrator.table_name)
        .await?;
    for (version, index, table, predicate) in [
        (
            20261202101300,
            "accounts_operations_created_at",
            "accounts",
            None,
        ),
        (
            20261202101400,
            "security_events_operations_login_created_at",
            "security_events",
            Some("(kind = 'login_succeeded'::text)"),
        ),
    ] {
        if applied.iter().any(|migration| migration.version == version) {
            continue;
        }
        if applied.is_empty() {
            // During initial installation the tables are new. Using the
            // original DDL avoids waiting on unrelated snapshots in this database.
            migrator
                .run_direct(Some(version), connection, false)
                .await?;
            continue;
        }
        // Apply predecessors before inspecting or building this index. This
        // also keeps the first index on the online path if the second was
        // already built without a receipt.
        migrator
            .run_direct(Some(version - 1), connection, false)
            .await?;
        let migration = migrator
            .iter()
            .find(|migration| migration.version == version)
            .ok_or(MigrateError::VersionMissing(version))?;
        // Use the original index definition and retain its original checksum.
        // Only the portal's execution of these two statements changes.
        let definition = migration
            .sql
            .as_ref()
            .strip_prefix("CREATE INDEX ")
            .ok_or_else(|| {
                sqlx::Error::Protocol(format!(
                    "migration {version}: expected a CREATE INDEX statement for {index}"
                ))
            })?;
        let existing: Option<(bool, bool, String)> = sqlx::query_as(
            "SELECT i.indisvalid AND i.indisready,
                i.indrelid = to_regclass(format('%I.%I', current_schema(), $2::text))
                    AND m.amname = 'btree' AND op.opcdefault AND NOT i.indisunique
                    AND i.indnkeyatts = 1 AND i.indnatts = 1 AND i.indoption[0] = 0
                    AND pg_get_indexdef(i.indexrelid, 1, true) = 'created_at'
                    AND pg_get_expr(i.indpred, i.indrelid) IS NOT DISTINCT FROM $3,
                format('DROP INDEX CONCURRENTLY %I.%I', current_schema(), c.relname)
             FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
             JOIN pg_am m ON m.oid = c.relam
             LEFT JOIN pg_opclass op ON op.oid = i.indclass[0]
             WHERE c.relname = $1 AND c.relnamespace = to_regnamespace(current_schema())",
        )
        .bind(index)
        .bind(table)
        .bind(predicate)
        .fetch_optional(&mut *connection)
        .await?;
        let needs_build = match existing {
            Some((_, false, _)) => {
                return Err(sqlx::Error::Protocol(format!(
                    "migration {version}: index {index} has a different definition"
                ))
                .into());
            }
            Some((false, true, drop_index)) => {
                sqlx::query(sqlx::AssertSqlSafe(drop_index))
                    .execute(&mut *connection)
                    .await
                    .map_err(|error| MigrateError::ExecuteMigration(error, version))?;
                true
            }
            Some((true, true, _)) => false,
            None => true,
        };
        if needs_build {
            // Concurrent index DDL must run outside a transaction. The
            // session advisory lock still serializes portal migrators.
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "CREATE INDEX CONCURRENTLY {definition}"
            )))
            .execute(&mut *connection)
            .await
            .map_err(|error| MigrateError::ExecuteMigration(error, version))?;
        }
        // A retry can record a completed build whose receipt was interrupted.
        connection.skip(&migrator.table_name, migration).await?;
    }
    if !applied
        .iter()
        .any(|migration| migration.version == display_name_cutover::CANONICAL_DISPLAY_NAME)
    {
        display_name_cutover::apply(connection, &migrator).await?;
    }
    migrator.run_direct(None, connection, false).await?;
    connection.unlock().await?;
    guard.unlocked = true;
    Ok(())
}

/// Readiness probe: one round trip to PostgreSQL.
pub async fn ping(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT 1").execute(pool).await.map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrations_are_embedded_in_order() {
        let versions: Vec<i64> = MIGRATOR.iter().map(|m| m.version).collect();
        let mut sorted = versions.clone();
        sorted.sort_unstable();
        assert!(!versions.is_empty());
        assert_eq!(versions, sorted);
    }
}

pub mod outbox;

pub mod retry;

pub mod transaction;

/// Establish the shared three-second transaction-wide mutation lock deadline.
/// Transaction-local `oteryn.mutation_lock_cap_ms` and
/// `oteryn.mutation_statement_cap_ms` can retain stricter caller limits.
pub async fn mutation_budget(connection: &mut PgConnection) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT set_config('oteryn.mutation_deadline', coalesce(nullif(current_setting('oteryn.mutation_deadline',true),''),(extract(epoch FROM clock_timestamp())+3)::text),true)")
        .execute(&mut *connection).await?;
    sqlx::query(
        "SELECT set_config('lock_timeout',
                    greatest(1, least(remaining, nullif(current_setting('oteryn.mutation_lock_cap_ms',true),'')::bigint))::text || 'ms',true),
                set_config('statement_timeout',
                    greatest(1, least(remaining, nullif(current_setting('oteryn.mutation_statement_cap_ms',true),'')::bigint))::text || 'ms',true)
         FROM (SELECT greatest(1,ceil((current_setting('oteryn.mutation_deadline')::numeric
                     -extract(epoch FROM clock_timestamp()))*1000))::bigint AS remaining) budget",
    )
        .execute(connection).await?;
    Ok(())
}

/// Revalidate a browser session after locking its account. Hold the session
/// lock through commit so revocation and the authorized write serialize.
pub async fn live_browser_session(
    connection: &mut PgConnection,
    account: sqlx::types::Uuid,
    hash: &[u8],
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "WITH locked AS MATERIALIZED (
             SELECT account_id, authorization_generation, idle_expires_at, absolute_expires_at
             FROM web_sessions WHERE id_hash=$1 FOR SHARE
         )
         SELECT EXISTS(SELECT 1 FROM locked s JOIN accounts a ON a.id=$2
             WHERE s.account_id=a.id AND s.authorization_generation=a.native_security_generation
             AND s.idle_expires_at>clock_timestamp()
             AND s.absolute_expires_at>clock_timestamp())",
    )
    .bind(hash)
    .bind(account)
    .fetch_one(connection)
    .await
}

/// Isolation for database-wide advisory locks in schema-based PostgreSQL tests.
#[cfg(feature = "test-support")]
pub mod test_support;

pub mod ingest_budget;

/// The caller holds the RBAC writer fence after locking the affected accounts.
/// Every protected membership being removed needs an eligible survivor.
pub async fn protected_role_survives(
    connection: &mut PgConnection,
    account: sqlx::types::Uuid,
    role: Option<sqlx::types::Uuid>,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT NOT EXISTS (
            SELECT 1 FROM account_roles mine JOIN roles r ON r.id=mine.role_id
            WHERE mine.account_id=$1 AND ($2::uuid IS NULL OR r.id=$2)
              AND r.key IN ('owner','platform_admin')
              AND NOT EXISTS (
                SELECT 1 FROM account_roles other JOIN accounts a ON a.id=other.account_id
                WHERE other.role_id=r.id AND a.id<>$1
                  AND a.status='active' AND a.email_verified_at IS NOT NULL
                  AND NOT EXISTS (
                    SELECT 1 FROM account_terminations t
                    WHERE t.account_id=a.id AND t.cancelled_at IS NULL AND t.finalized_at IS NULL
                  )
              )
        )",
    )
    .bind(account)
    .bind(role)
    .fetch_one(connection)
    .await
}
