//! PostgreSQL pool and migrations for the Oteryn portal.

use sqlx::{
    Connection, PgConnection, Postgres, Transaction,
    migrate::{Migrate, MigrateError, Migration, Migrator},
    pool::PoolConnection,
    postgres::{PgConnectOptions, PgPool, PgPoolOptions},
};
use std::time::Duration;
use tokio::time::Instant;

mod display_name_cutover;

/// Embedded migrations from `portal-rs/migrations`. Use [`migrate`] to apply
/// them with the upgrade guards on an existing database.
pub static MIGRATOR: PortalMigrator = PortalMigrator(sqlx::migrate!("../../migrations"));

const PENDING_REFUND_RENAME: i64 = 20261205043000;
const PENDING_REFUND_COMPATIBILITY: i64 = 20261220121800;

/// Runs the embedded SQLx migrations under the same advisory locks as
/// [`migrate`], waiting for them without holding a statement snapshot.
#[derive(Debug)]
pub struct PortalMigrator(Migrator);

impl PortalMigrator {
    pub fn iter(&self) -> std::slice::Iter<'_, Migration> {
        self.0.iter()
    }

    /// The receipt table the migrations are recorded in.
    pub fn table_name(&self) -> &str {
        &self.0.table_name
    }

    pub async fn run(&self, pool: &PgPool) -> Result<(), MigrateError> {
        self.run_on(pool.acquire().await?).await
    }

    /// Applies pending migrations on a session configured by the caller.
    pub async fn run_on(&self, connection: PoolConnection<Postgres>) -> Result<(), MigrateError> {
        self.locked(connection, Plan::Up(None)).await
    }

    pub async fn run_to(&self, target: i64, pool: &PgPool) -> Result<(), MigrateError> {
        self.locked(pool.acquire().await?, Plan::Up(Some(target)))
            .await
    }

    pub async fn undo(&self, pool: &PgPool, target: i64) -> Result<(), MigrateError> {
        self.locked(pool.acquire().await?, Plan::Undo(target)).await
    }

    fn without_locking(&self) -> Migrator {
        Migrator {
            migrations: self.0.migrations.clone(),
            locking: false,
            ..Migrator::DEFAULT
        }
    }

    async fn locked(
        &self,
        connection: PoolConnection<Postgres>,
        plan: Plan,
    ) -> Result<(), MigrateError> {
        let mut session = MigrationSession::lock(connection).await?;
        let migrator = self.without_locking();
        match plan {
            Plan::Up(target) => {
                migrator
                    .run_direct(target, session.connection(), false)
                    .await?
            }
            Plan::Undo(target) => migrator.undo(session.connection(), target).await?,
        }
        session.release().await
    }
}

enum Plan {
    Up(Option<i64>),
    Undo(i64),
}

/// Connection limit of a pool when the deployment names none.
pub const DEFAULT_MAX_CONNECTIONS: u32 = 16;

/// A pooled connection that rested at least this long is tested before reuse.
const CHECK_AFTER_IDLE: Duration = Duration::from_secs(5);

/// Creates a lazily connecting pool, so the web process starts without a reachable database.
pub fn lazy_pool(database_url: &str) -> Result<PgPool, sqlx::Error> {
    lazy_pool_sized(database_url, DEFAULT_MAX_CONNECTIONS)
}

/// [`lazy_pool`] with the caller's connection limit.
pub fn lazy_pool_sized(database_url: &str, max_connections: u32) -> Result<PgPool, sqlx::Error> {
    let options: PgConnectOptions = database_url.parse()?;
    let hold_hours = std::env::var("OTERYN_WALLET_SENSITIVE_HOLD_HOURS")
        .ok()
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(24);
    Ok(
        pool_options(max_connections, CHECK_AFTER_IDLE).connect_lazy_with(
            options.options([("oteryn.wallet_sensitive_hold_hours", hold_hours.to_string())]),
        ),
    )
}

/// The pool already tests a connection when it is returned, so testing it again
/// moments later only adds a round trip. After a database restart a recently used
/// connection can therefore fail once; [`connection_lost`] recognizes that error.
fn pool_options(max_connections: u32, check_after: Duration) -> PgPoolOptions {
    use sqlx::Connection;
    PgPoolOptions::new()
        .max_connections(max_connections)
        .test_before_acquire(false)
        .before_acquire(move |connection, usage| {
            Box::pin(async move {
                if usage.idle_for >= check_after {
                    // An error discards the connection and the pool takes another.
                    connection.ping().await?;
                }
                Ok(true)
            })
        })
}

/// The same database and limits, with every connection tested before reuse, for
/// a long-running loop that ends on a database error. Use it before the first query.
pub fn tested_pool(pool: &PgPool) -> PgPool {
    pool.options()
        .clone()
        .test_before_acquire(true)
        .connect_lazy_with((*pool.connect_options()).clone())
}

/// A connection that answered just now, for work that must not be lost to one
/// the server has already closed.
pub async fn tested_connection(pool: &PgPool) -> Result<PoolConnection<Postgres>, sqlx::Error> {
    use sqlx::Connection;
    // Every pooled connection may be dead; the last round opens a new one.
    for _ in 0..pool.options().get_max_connections() {
        let mut connection = pool.acquire().await?;
        if connection.ping().await.is_ok() {
            return Ok(connection);
        }
        connection.close_on_drop();
    }
    let mut connection = pool.acquire().await?;
    connection.ping().await?;
    Ok(connection)
}

/// [`PgPool::begin`] on a [`tested_connection`]. The transaction owns the
/// connection, so commit and rollback return it to the pool.
pub async fn begin_tested(
    pool: &PgPool,
) -> Result<sqlx::Transaction<'static, Postgres>, sqlx::Error> {
    sqlx::Transaction::begin(tested_connection(pool).await?, None).await
}

/// The server closed the connection or is restarting: the statement has no
/// answer, and a new attempt on another connection can succeed.
pub fn connection_lost(error: &sqlx::Error) -> bool {
    match error {
        sqlx::Error::Io(_) => true,
        sqlx::Error::Database(error) => error
            .code()
            .is_some_and(|code| code.starts_with("08") || code.starts_with("57P0")),
        _ => false,
    }
}

/// Return the connection that answered within the probe deadline. Repeat only
/// work that is safe after an unknown result, using this same connection.
pub async fn reconnected(pool: &PgPool, error: &sqlx::Error) -> Option<PoolConnection<Postgres>> {
    if !connection_lost(error) {
        return None;
    }
    tokio::time::timeout(RECONNECT_PROBE, tested_connection(pool))
        .await
        .ok()?
        .ok()
}

/// How long [`reconnected`] waits for an answer.
const RECONNECT_PROBE: Duration = Duration::from_secs(3);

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

/// A session holding the portal and SQLx migration locks. Dropping it before
/// [`MigrationSession::release`] closes the session, which releases both locks,
/// so a failure or cancellation never leaves them held on a pooled connection.
#[derive(Debug)]
pub struct MigrationSession {
    connection: PoolConnection<Postgres>,
    unlocked: bool,
}

impl Drop for MigrationSession {
    fn drop(&mut self) {
        if !self.unlocked {
            self.connection.close_on_drop();
        }
    }
}

impl MigrationSession {
    /// Waits for both migration locks without holding a statement snapshot.
    pub async fn acquire(pool: &PgPool) -> Result<Self, MigrateError> {
        Self::lock(pool.acquire().await?).await
    }

    async fn lock(connection: PoolConnection<Postgres>) -> Result<Self, MigrateError> {
        let mut session = Self {
            connection,
            unlocked: false,
        };
        // The portal lock uses a separate key space and serializes portal
        // migrators across the periods where online DDL needs the SQLx lock free.
        wait_for_migration_lock(session.connection(), TRY_PORTAL_MIGRATION_LOCK).await?;
        wait_for_migration_lock(session.connection(), TRY_SQLX_MIGRATION_LOCK).await?;
        Ok(session)
    }

    /// The locked session, for reads that must agree with the migration state.
    pub fn connection(&mut self) -> &mut PgConnection {
        &mut self.connection
    }

    /// Applies every pending migration in one transaction with the original
    /// DDL. Only for a first installation that holds no live data: a failure
    /// leaves the schema and its ledger as they were for the next attempt.
    pub async fn bootstrap(&mut self) -> Result<(), MigrateError> {
        let mut tx = self.connection().begin().await?;
        apply_pending(&mut tx, true).await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn release(mut self) -> Result<(), MigrateError> {
        let connection = self.connection();
        connection.unlock().await?;
        sqlx::query(RELEASE_PORTAL_MIGRATION_LOCK)
            .execute(connection)
            .await?;
        self.unlocked = true;
        Ok(())
    }
}

const TRY_PORTAL_MIGRATION_LOCK: &str =
    "SELECT pg_try_advisory_lock(x'4f544552'::int, x'4d494752'::int)";
const RELEASE_PORTAL_MIGRATION_LOCK: &str =
    "SELECT pg_advisory_unlock(x'4f544552'::int, x'4d494752'::int)";
// Match SQLx's PostgreSQL database lock key.
const TRY_SQLX_MIGRATION_LOCK: &str =
    "SELECT pg_try_advisory_lock(x'3d32ad9e'::int * crc32(convert_to(current_database(), 'UTF8')))";

async fn wait_for_migration_lock(
    connection: &mut PgConnection,
    try_lock: &'static str,
) -> Result<(), MigrateError> {
    // Release each statement snapshot between attempts so an index build can
    // finish waiting for old snapshots even when other portal migrators queue.
    let mut retry = tokio::time::interval(Duration::from_millis(25));
    loop {
        retry.tick().await;
        if sqlx::query_scalar(try_lock)
            .fetch_one(&mut *connection)
            .await?
        {
            return Ok(());
        }
    }
}

/// Applies pending migrations. Use this entry point for all concurrent
/// migrators targeting the same portal schema.
pub async fn migrate(pool: &PgPool) -> Result<(), MigrateError> {
    let mut retries = 0;
    loop {
        match migrate_once(pool).await {
            Err(MigrateError::ExecuteMigration(sqlx::Error::Database(error), version))
                if retries < 2
                    && matches!(version, 20261202101300 | 20261202101400)
                    && error.code().as_deref() == Some("40P01") =>
            {
                // The failed attempt closed its session and released its locks.
                retries += 1;
                tokio::time::sleep(Duration::from_millis(100 * retries)).await;
            }
            result => return result,
        }
    }
}

async fn migrate_once(pool: &PgPool) -> Result<(), MigrateError> {
    let mut session = MigrationSession::acquire(pool).await?;
    apply_pending(session.connection(), false).await?;
    session.release().await
}

/// Applies pending migrations under both migration locks. A bootstrap runs
/// inside one transaction, so it uses the original index DDL throughout.
async fn apply_pending(connection: &mut PgConnection, bootstrap: bool) -> Result<(), MigrateError> {
    let migrator = MIGRATOR.without_locking();
    connection
        .ensure_migrations_table(&migrator.table_name)
        .await?;
    if let Some(version) = connection.dirty_version(&migrator.table_name).await? {
        return Err(MigrateError::Dirty(version));
    }
    prepare_store_catalog(connection, &migrator).await?;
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
        if applied.is_empty() || bootstrap {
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
        if let Some((_, false, _)) = existing {
            return Err(sqlx::Error::Protocol(format!(
                "migration {version}: index {index} has a different definition"
            ))
            .into());
        }
        if !matches!(existing, Some((true, true, _))) {
            // A blocking SQLx lock waiter can hold a snapshot that concurrent
            // index DDL needs to drain. Release its lock for both DROP and CREATE.
            connection.unlock().await?;
            if let Some((false, true, drop_index)) = existing {
                sqlx::query(sqlx::AssertSqlSafe(drop_index))
                    .execute(&mut *connection)
                    .await
                    .map_err(|error| MigrateError::ExecuteMigration(error, version))?;
            }
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "CREATE INDEX CONCURRENTLY {definition}"
            )))
            .execute(&mut *connection)
            .await
            .map_err(|error| MigrateError::ExecuteMigration(error, version))?;
            wait_for_migration_lock(connection, TRY_SQLX_MIGRATION_LOCK).await?;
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
    if !bootstrap
        && !applied
            .iter()
            .any(|migration| migration.version == PENDING_REFUND_RENAME)
    {
        let compatibility = migrator
            .iter()
            .find(|migration| migration.version == PENDING_REFUND_COMPATIBILITY)
            .ok_or(MigrateError::VersionMissing(PENDING_REFUND_COMPATIBILITY))?;
        migrator
            .run_direct(Some(PENDING_REFUND_RENAME - 1), connection, false)
            .await?;
        // Commit both schema changes and their receipts together so running
        // workers always have charge_id. Release the table lock before
        // applying the intervening migrations.
        let mut tx = connection.begin().await?;
        migrator
            .run_direct(Some(PENDING_REFUND_RENAME), &mut *tx, false)
            .await?;
        tx.apply(&migrator.table_name, compatibility).await?;
        tx.commit().await?;
    }
    if !applied
        .iter()
        .any(|migration| migration.version == display_name_cutover::DISPLAY_NAME_SYNC)
    {
        display_name_cutover::reconcile_and_install_mirror(connection, &migrator).await?;
    }
    migrator.run_direct(None, connection, false).await
}

async fn prepare_store_catalog(
    connection: &mut PgConnection,
    migrator: &Migrator,
) -> Result<(), MigrateError> {
    let offers_exist: bool = sqlx::query_scalar("SELECT to_regclass('store_offers') IS NOT NULL")
        .fetch_one(&mut *connection)
        .await?;
    let legacy_version = if offers_exist {
        sqlx::query_scalar(
            "SELECT NOT EXISTS (SELECT FROM _sqlx_migrations WHERE version=20261112100004)",
        )
        .fetch_one(&mut *connection)
        .await?
    } else {
        false
    };
    if legacy_version {
        let mut tx = connection.begin().await?;
        // Prevent catalogue activation or insertion while historical rows are staged.
        sqlx::query("LOCK TABLE store_active_catalog, store_offers IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *tx)
            .await?;
        let legacy: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM store_offers WHERE currency <> 'COINS')",
        )
        .fetch_one(&mut *tx)
        .await?;
        if legacy {
            sqlx::raw_sql(include_str!("store_catalog_upgrade.sql"))
                .execute(&mut *tx)
                .await?;
            migrator
                .run_direct(Some(20261203110000), &mut *tx, false)
                .await?;
            tx.commit().await?;
            return Ok(());
        }
        tx.rollback().await?;
    }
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

    /// One pooled connection, returned to the pool and then closed by the server.
    async fn pool_with_closed_connection(
        url: &str,
        check_after: Duration,
    ) -> Result<PgPool, Box<dyn std::error::Error>> {
        let pool = pool_options(1, check_after).connect_lazy(url)?;
        close_pooled_connection(&pool, url).await?;
        Ok(pool)
    }

    async fn close_pooled_connection(
        pool: &PgPool,
        url: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let admin = PgPool::connect(url).await?;
        let backend: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(pool)
            .await?;
        tokio::time::timeout(Duration::from_secs(10), async {
            while pool.num_idle() != 1 {
                tokio::task::yield_now().await;
            }
            sqlx::query("SELECT pg_terminate_backend($1)")
                .bind(backend)
                .execute(&admin)
                .await?;
            while sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE pid=$1)")
                .bind(backend)
                .fetch_one(&admin)
                .await?
            {
                tokio::task::yield_now().await;
            }
            Ok::<_, sqlx::Error>(())
        })
        .await??;
        admin.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn postgres_tested_pool_replaces_a_recently_used_closed_connection()
    -> Result<(), Box<dyn std::error::Error>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            return Ok(());
        };
        let pool = tested_pool(&pool_options(1, Duration::from_secs(3600)).connect_lazy(&url)?);
        close_pooled_connection(&pool, &url).await?;
        ping(&pool).await?;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn postgres_recent_connection_is_reused_without_a_test()
    -> Result<(), Box<dyn std::error::Error>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            return Ok(());
        };
        let pool = pool_with_closed_connection(&url, Duration::from_secs(3600)).await?;
        let lost = sqlx::query("SELECT 1").execute(&pool).await;
        assert!(lost.is_err_and(|error| connection_lost(&error)));
        // The failed connection is discarded; the next request gets a new one.
        sqlx::query("SELECT 1").execute(&pool).await?;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn postgres_rested_connection_is_tested_before_reuse()
    -> Result<(), Box<dyn std::error::Error>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            return Ok(());
        };
        let pool = pool_with_closed_connection(&url, Duration::ZERO).await?;
        sqlx::query("SELECT 1").execute(&pool).await?;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn postgres_tested_connection_replaces_a_closed_one()
    -> Result<(), Box<dyn std::error::Error>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            return Ok(());
        };
        let pool = pool_with_closed_connection(&url, Duration::from_secs(3600)).await?;
        let mut connection = tested_connection(&pool).await?;
        sqlx::query("SELECT 1").execute(&mut *connection).await?;
        drop(connection);
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn postgres_tested_transaction_replaces_a_closed_connection()
    -> Result<(), Box<dyn std::error::Error>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            return Ok(());
        };
        let pool = pool_with_closed_connection(&url, Duration::from_secs(3600)).await?;
        let mut tx = begin_tested(&pool).await?;
        sqlx::query("SELECT 1").execute(&mut *tx).await?;
        tx.commit().await?;
        // The only connection is back in the pool.
        ping(&pool).await?;
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn postgres_repeatable_work_runs_again_after_a_closed_connection()
    -> Result<(), Box<dyn std::error::Error>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            return Ok(());
        };
        let pool = pool_with_closed_connection(&url, Duration::from_secs(3600)).await?;
        let Err(lost) = ping(&pool).await else {
            return Err("the closed connection answered".into());
        };
        let mut live = reconnected(&pool, &lost)
            .await
            .ok_or("missing live connection")?;
        assert!(pool.try_acquire().is_none());
        sqlx::query("SELECT 1").execute(&mut *live).await?;
        drop(live);
        ping(&pool).await?;
        assert!(
            reconnected(&pool, &sqlx::Error::RowNotFound)
                .await
                .is_none()
        );
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn silent_database_is_not_reconnected() -> Result<(), Box<dyn std::error::Error>> {
        // The system accepts the connection; nothing ever answers on it.
        let silent = std::net::TcpListener::bind("127.0.0.1:0")?;
        let url = format!("postgres://portal@{}/portal", silent.local_addr()?);
        let pool = pool_options(1, Duration::ZERO).connect_lazy(&url)?;
        let lost = sqlx::Error::Io(std::io::ErrorKind::ConnectionReset.into());
        assert!(pool.options().get_acquire_timeout() > 2 * RECONNECT_PROBE);
        let answered = tokio::time::timeout(2 * RECONNECT_PROBE, reconnected(&pool, &lost)).await?;
        assert!(answered.is_none());
        Ok(())
    }

    #[test]
    fn only_a_lost_connection_is_recognized() {
        assert_eq!(CHECK_AFTER_IDLE, Duration::from_secs(5));
        assert!(connection_lost(&sqlx::Error::Io(
            std::io::ErrorKind::UnexpectedEof.into()
        )));
        assert!(!connection_lost(&sqlx::Error::PoolTimedOut));
        assert!(!connection_lost(&sqlx::Error::RowNotFound));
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

pub mod admin_delivery;
pub mod ingest_budget;

/// The caller holds the RBAC writer fence after locking the affected accounts.
/// Every protected membership being removed needs a survivor with confirmed
/// staff TOTP. Hold that enrollment through commit. A concurrently locked
/// enrollment is waited for within the mutation budget and rechecked after the
/// wait, so a reset is never counted and a busy survivor is never treated as
/// missing; a budget timeout surfaces as a retryable storage error.
pub async fn protected_role_survives(
    connection: &mut PgConnection,
    account: sqlx::types::Uuid,
    role: Option<sqlx::types::Uuid>,
) -> Result<bool, sqlx::Error> {
    mutation_budget(&mut *connection).await?;
    sqlx::query_scalar(
        "SELECT NOT EXISTS (
            SELECT 1 FROM account_roles mine JOIN roles r ON r.id=mine.role_id
            WHERE mine.account_id=$1 AND ($2::uuid IS NULL OR r.id=$2)
              AND r.key IN ('owner','platform_admin')
              AND NOT EXISTS (
                SELECT 1 FROM account_roles other
                JOIN accounts a ON a.id=other.account_id
                JOIN account_mfa_totp m ON m.account_id=a.id AND m.confirmed
                WHERE other.role_id=r.id AND a.id<>$1
                  AND a.status='active' AND a.email_verified_at IS NOT NULL
                  AND NOT EXISTS (
                    SELECT 1 FROM account_terminations t
                    WHERE t.account_id=a.id AND t.cancelled_at IS NULL AND t.finalized_at IS NULL
                  )
                FOR SHARE OF m
              )
        )",
    )
    .bind(account)
    .bind(role)
    .fetch_one(connection)
    .await
}

#[cfg(test)]
mod store_catalog_upgrade_tests {
    use super::*;
    use sqlx::AssertSqlSafe;

    #[tokio::test]
    async fn postgres_migrate_preserves_legacy_store_catalog_and_enforces_active_currency()
    -> Result<(), Box<dyn std::error::Error>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            return Ok(());
        };
        let root = PgPool::connect(&url).await?;
        let schema: String =
            sqlx::query_scalar("SELECT 'store_upgrade_'||replace(uuidv7()::text,'-','')")
                .fetch_one(&root)
                .await?;
        sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&root)
            .await?;
        let search = schema.clone();
        let pool = PgPoolOptions::new()
            .after_connect(move |db, _| {
                let search = search.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path',$1,false)")
                        .bind(search)
                        .execute(db)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        MIGRATOR.run_to(20261112090003, &pool).await?;
        sqlx::raw_sql(
            "INSERT INTO store_price_list_imports(catalog_revision,canonical_bytes,imported_by)
             VALUES(repeat('a',64),'legacy document',uuidv7()),(repeat('b',64),'current document',uuidv7());
             INSERT INTO store_offers(catalog_revision,offer_key,currency,unit_price,max_quantity,purchasable,canonical_bytes)
             VALUES(repeat('a',64),'legacy','TRANSFERABLE_COINS',25,1,true,'legacy offer'),
                   (repeat('b',64),'current','COINS',25,1,true,'current offer');
             UPDATE store_active_catalog SET catalog_revision=repeat('a',64), activated_by=uuidv7();",
        ).execute(&pool).await?;
        migrate(&pool).await?;
        migrate(&pool).await?;
        let history: (String, Vec<u8>, Vec<u8>) = sqlx::query_as(
            "SELECT currency,o.canonical_bytes,i.canonical_bytes
             FROM store_offers o JOIN store_price_list_imports i USING(catalog_revision)
             WHERE offer_key='legacy'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(
            history,
            (
                "TRANSFERABLE_COINS".into(),
                b"legacy offer".to_vec(),
                b"legacy document".to_vec()
            )
        );
        let active: Option<String> =
            sqlx::query_scalar("SELECT catalog_revision FROM store_active_catalog")
                .fetch_one(&pool)
                .await?;
        assert_eq!(active, None);
        assert!(
            sqlx::query("UPDATE store_active_catalog SET catalog_revision=repeat('a',64)")
                .execute(&pool)
                .await
                .is_err()
        );
        assert!(sqlx::query("INSERT INTO store_offers(catalog_revision,offer_key,currency,unit_price,max_quantity,purchasable,canonical_bytes)
            VALUES(repeat('b',64),'invalid','TRANSFERABLE_COINS',25,1,true,'invalid')")
            .execute(&pool).await.is_err());
        sqlx::query("UPDATE store_active_catalog SET catalog_revision=repeat('b',64)")
            .execute(&pool)
            .await?;
        pool.close().await;
        crate::test_support::drop_fixture_schema(&root, &schema).await?;
        Ok(())
    }
}
