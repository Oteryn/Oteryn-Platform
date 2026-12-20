//! Guards the embedded migration set. sqlx keys applied migrations by their
//! numeric version, so two files with the same version prefix make
//! `migrate run` fail on a real database even though everything compiles.

#[path = "migrations/display_names.rs"]
mod display_names;

use std::collections::BTreeMap;

use oteryn_db::{MIGRATOR, migrate};
use sqlx::{
    AssertSqlSafe, Connection, PgConnection, PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};

#[test]
fn migration_versions_are_unique() {
    let mut seen: BTreeMap<i64, Vec<String>> = BTreeMap::new();
    for migration in oteryn_db::MIGRATOR.iter() {
        // A reversible pair shares one version; only up migrations count.
        if migration.migration_type.is_down_migration() {
            continue;
        }
        seen.entry(migration.version)
            .or_default()
            .push(migration.description.to_string());
    }
    let duplicates: Vec<_> = seen.iter().filter(|(_, names)| names.len() > 1).collect();
    assert!(
        duplicates.is_empty(),
        "duplicate migration versions in portal-rs/migrations: {duplicates:?}"
    );
}

#[test]
fn migrations_are_embedded() {
    assert!(oteryn_db::MIGRATOR.iter().next().is_some());
}

/// Versions are 14-digit UTC timestamps (`YYYYMMDDhhmmss`). A shorter or
/// longer prefix still compiles but sorts out of order, so the migration
/// would run before or after the schema it was written against.
#[test]
fn migration_versions_are_fourteen_digit_timestamps() {
    let malformed: Vec<_> = oteryn_db::MIGRATOR
        .iter()
        .filter(|migration| !(10_000_000_000_000..100_000_000_000_000).contains(&migration.version))
        .map(|migration| (migration.version, migration.description.to_string()))
        .collect();
    assert!(
        malformed.is_empty(),
        "migration versions must be 14-digit timestamps: {malformed:?}"
    );
}

#[tokio::test]
async fn competing_migrators_install_operations_indexes() -> Result<(), Box<dyn std::error::Error>>
{
    use oteryn_db::MIGRATOR;
    use sqlx::{
        ConnectOptions, PgPool, Postgres,
        migrate::{MigrateDatabase, MigrateError},
        pool::PoolConnection,
        postgres::PgConnectOptions,
    };
    use tokio::time::{Duration, timeout};

    async fn wait_until_blocked(
        pool: &PgPool,
        waiter: i32,
        blocker: i32,
    ) -> Result<(), sqlx::Error> {
        while !sqlx::query_scalar::<_, bool>("SELECT $1 = ANY(pg_blocking_pids($2))")
            .bind(blocker)
            .bind(waiter)
            .fetch_one(pool)
            .await?
        {}
        Ok(())
    }

    async fn run_migrator(mut connection: PoolConnection<Postgres>) -> Result<(), MigrateError> {
        // An unsuccessful migration can leave the session lock held.
        connection.close_on_drop();
        // This isolated database exercises two unmodified SQLx runners.
        let stock = sqlx::migrate::Migrator::with_migrations(MIGRATOR.iter().cloned().collect());
        let result = stock.run(&mut *connection).await;
        let closed = connection.close().await;
        result.and(closed.map_err(Into::into))
    }

    let options: PgConnectOptions = std::env::var("PORTAL_TEST_DATABASE_URL")?.parse()?;
    let name = format!("migration_race_{}", sqlx::types::Uuid::now_v7().simple());
    let options = options.database(&name);
    let url = options.to_url_lossy();
    Postgres::create_database(url.as_str()).await?;
    let result = async {
        let pool = PgPool::connect_with(options).await?;
        let result = async {
            MIGRATOR.run_to(20261202101200, &pool).await?;
            let mut writer = pool.begin().await?;
            sqlx::query("LOCK TABLE accounts IN SHARE ROW EXCLUSIVE MODE")
                .execute(&mut *writer)
                .await?;
            let writer_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(&mut *writer)
                .await?;
            let mut first = pool.acquire().await?;
            let first_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(&mut *first)
                .await?;
            let mut peer = pool.acquire().await?;
            let peer_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(&mut *peer)
                .await?;
            // Park the first index build behind the writer until the peer is
            // waiting for the first migrator's advisory lock.
            let (first, peer, release) = timeout(Duration::from_secs(30), async {
                tokio::join!(
                    run_migrator(first),
                    async {
                        wait_until_blocked(&pool, first_pid, writer_pid).await?;
                        run_migrator(peer).await
                    },
                    async {
                        wait_until_blocked(&pool, peer_pid, first_pid).await?;
                        writer.rollback().await
                    },
                )
            })
            .await?;
            release?;
            first?;
            peer?;
            let indexes: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_index WHERE indisvalid AND indisready
                   AND indexrelid IN ('accounts_operations_created_at'::regclass,
                                      'security_events_operations_login_created_at'::regclass)",
            )
            .fetch_one(&pool)
            .await?;
            assert_eq!(indexes, 2);
            Ok::<_, Box<dyn std::error::Error>>(())
        }
        .await;
        pool.close().await;
        result
    }
    .await;
    Postgres::drop_database(url.as_str()).await?;
    result
}

#[tokio::test]
async fn reward_due_index_migration_leaves_reads_available()
-> Result<(), Box<dyn std::error::Error>> {
    use oteryn_db::MIGRATOR;
    use sqlx::{AssertSqlSafe, PgPool, postgres::PgPoolOptions};
    use tokio::time::{Duration, timeout};

    let root = PgPool::connect(&std::env::var("PORTAL_TEST_DATABASE_URL")?).await?;
    let schema: String =
        sqlx::query_scalar("SELECT 'reward_index_' || replace(uuidv7()::text,'-','')")
            .fetch_one(&root)
            .await?;
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let search_path = schema.clone();
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .after_connect(move |c, _| {
            let path = search_path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(path)
                    .execute(c)
                    .await?;
                Ok(())
            })
        })
        .connect(&std::env::var("PORTAL_TEST_DATABASE_URL")?)
        .await?;

    MIGRATOR.run_to(20261118140000, &pool).await?;
    let index_exists: bool =
        sqlx::query_scalar("SELECT to_regclass('referral_campaign_premium_due') IS NOT NULL")
            .fetch_one(&pool)
            .await?;
    assert!(
        !index_exists,
        "the index build belongs in its own migration"
    );

    let account: sqlx::types::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(id,email,password_hash,status,locale)
        VALUES(uuidv7(),'reward-index@example.test','test-only','active','en') RETURNING id",
    )
    .fetch_one(&pool)
    .await?;
    let mut writer = pool.begin().await?;
    sqlx::query(
        "INSERT INTO referral_campaign_rewards(operation_key,account_id,kind,amount)
                 VALUES('before',$1,'premium',1)",
    )
    .bind(account)
    .execute(&mut *writer)
    .await?;

    let migration_pool = pool.clone();
    let migration = tokio::spawn(async move { oteryn_db::migrate(&migration_pool).await });
    // Hold a writer open so the index build queues its table lock. A queued
    // ACCESS EXCLUSIVE request would also stall readers arriving behind it.
    timeout(Duration::from_secs(10), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                    SELECT 1 FROM pg_locks
                    WHERE relation='referral_campaign_rewards'::regclass
                      AND mode='ShareLock' AND NOT granted
                )",
            )
            .fetch_one(&pool)
            .await?;
            if waiting {
                return Ok::<_, sqlx::Error>(());
            }
            assert!(
                !migration.is_finished(),
                "index build did not wait for the writer"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;

    let mut reader = pool.begin().await?;
    sqlx::query("SET LOCAL lock_timeout='1s'")
        .execute(&mut *reader)
        .await?;
    let visible: i64 = sqlx::query_scalar("SELECT count(*) FROM referral_campaign_rewards")
        .fetch_one(&mut *reader)
        .await?;
    assert_eq!(visible, 0);
    reader.commit().await?;
    writer.commit().await?;
    timeout(Duration::from_secs(10), migration).await???;

    let valid: bool = sqlx::query_scalar(
        "SELECT indisvalid FROM pg_index
        WHERE indexrelid='referral_campaign_premium_due'::regclass",
    )
    .fetch_one(&pool)
    .await?;
    assert!(valid);
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    Ok(())
}

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

#[tokio::test]
async fn account_value_snapshot_excludes_character_enforcement() -> TestResult {
    let (root, pool, database) = create_migration_database().await?;
    let result = async {
        migrate(&pool).await?;
        let account: sqlx::types::Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
             VALUES ('eligibility@example.invalid','fixture','active','en',now()) RETURNING id",
        )
        .fetch_one(&pool)
        .await?;
        let restriction = |profile: Option<&str>| {
            sqlx::query(
                "INSERT INTO sanctions(account_id,category,status,public_reason,effective_at,expires_at,
                                       created_by,enforcement_profile,enforcement_character_id)
                 VALUES ($1,'restriction','active','Test restriction',now(),now()+interval '1 hour',
                         $1,$2,CASE WHEN $2 IS NOT NULL THEN uuidv7() END)",
            )
            .bind(account)
            .bind(profile.map(str::to_owned))
            .execute(&pool)
        };
        let eligibility = || {
            sqlx::query_scalar::<_, Option<String>>("SELECT account_value_snapshot_restriction($1)")
                .bind(account)
                .fetch_one(&pool)
        };
        restriction(Some("MUTE")).await?;
        let character_only = eligibility().await?;
        restriction(None).await?;
        let with_account_level = eligibility().await?;
        Ok::<_, Box<dyn std::error::Error>>((character_only, with_account_level))
    }
    .await;
    drop_migration_database(root, pool, database).await?;
    let (character_only, with_account_level) = result?;
    assert_eq!(character_only, None);
    assert_eq!(with_account_level.as_deref(), Some("sanction"));
    Ok(())
}

async fn create_migration_database() -> TestResult<(PgConnection, PgPool, String)> {
    let options: PgConnectOptions = std::env::var("PORTAL_TEST_DATABASE_URL")?.parse()?;
    let mut root = PgConnection::connect_with(&options).await?;
    // Some migrations use fixed schema names. Isolate those objects too.
    let database = format!("migration_test_{}", oteryn_core::new_id().simple());
    sqlx::query(AssertSqlSafe(format!(
        "CREATE DATABASE {database} TEMPLATE template0"
    )))
    .execute(&mut root)
    .await?;
    let pool = PgPoolOptions::new().connect_lazy_with(options.database(&database));
    Ok((root, pool, database))
}

async fn drop_migration_database(
    mut root: PgConnection,
    pool: PgPool,
    database: String,
) -> TestResult {
    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP DATABASE {database}")))
        .execute(&mut root)
        .await?;
    Ok(())
}

const INSERT_OPERATIONS_ACCOUNT: &str = "INSERT INTO accounts(email, password_hash, locale)
     VALUES (uuidv7()::text || '@statistics.example.test', 'fixture', 'en')";
const INSERT_OPERATIONS_LOGIN: &str = "INSERT INTO security_events(account_id, kind)
     SELECT id, 'login_succeeded' FROM accounts";

async fn migrate_across_schemas(
    peer_version: i64,
    run_peer: impl AsyncFnOnce(&PgPool) -> TestResult,
) -> TestResult {
    use tokio::time::{Duration, sleep, timeout};

    let (root, online, database) = create_migration_database().await?;
    let peer = PgPoolOptions::new().max_connections(1).connect_lazy_with(
        online
            .connect_options()
            .as_ref()
            .clone()
            .options([("search_path", "peer")]),
    );
    let result = async {
        sqlx::query("CREATE SCHEMA peer").execute(&online).await?;
        MIGRATOR.run_to(20261202101200, &online).await?;
        MIGRATOR.run_to(peer_version, &peer).await?;
        sqlx::query(INSERT_OPERATIONS_ACCOUNT)
            .execute(&peer)
            .await?;
        let peer_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&peer)
            .await?;
        let mut writer = online.begin().await?;
        sqlx::query(INSERT_OPERATIONS_ACCOUNT)
            .execute(&mut *writer)
            .await?;
        let writer_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *writer)
            .await?;
        let (online_result, peer_result) = timeout(Duration::from_secs(10), async {
            tokio::join!(migrate(&online), async {
                // Start the peer only after the real online index builder holds
                // the advisory lock and is blocked on this writer.
                while !sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS (
                        SELECT 1 FROM pg_stat_activity
                        WHERE datname = current_database()
                          AND query LIKE 'CREATE INDEX CONCURRENTLY accounts_operations_created_at%'
                          AND $1 = ANY(pg_blocking_pids(pid))
                    )",
                )
                .bind(writer_pid)
                .fetch_one(&online)
                .await?
                {
                    sleep(Duration::from_millis(5)).await;
                }
                let (migration, release) = tokio::join!(run_peer(&peer), async {
                    // Observe a completed poll or a legacy blocking SELECT
                    // before allowing PostgreSQL to reach its old-snapshot wait.
                    while !sqlx::query_scalar::<_, bool>(
                        "SELECT EXISTS (
                            SELECT 1 FROM pg_stat_activity WHERE pid = $1
                              AND ((query LIKE 'SELECT pg_try_advisory_lock(%'
                                    AND state = 'idle' AND backend_xmin IS NULL)
                                OR (query LIKE 'SELECT pg_advisory_lock(%'
                                    AND wait_event = 'advisory'))
                        )",
                    )
                    .bind(peer_pid)
                    .fetch_one(&online)
                    .await?
                    {
                        sleep(Duration::from_millis(5)).await;
                    }
                    writer.commit().await
                });
                release?;
                migration
            })
        })
        .await?;
        online_result?;
        peer_result?;
        assert_operations_indexes_installed(&online).await?;
        for pool in [&online, &peer] {
            let accounts: i64 = sqlx::query_scalar("SELECT count(*) FROM accounts")
                .fetch_one(pool)
                .await?;
            assert_eq!(accounts, 1);
        }
        Ok(())
    }
    .await;
    peer.close().await;
    drop_migration_database(root, online, database).await?;
    result
}

#[tokio::test]
async fn online_migrate_and_migrator_run_serialize_across_schemas() -> TestResult {
    migrate_across_schemas(20261202101200, async |peer| {
        MIGRATOR.run(peer).await?;
        assert_operations_indexes_installed(peer).await
    })
    .await
}

#[tokio::test]
async fn online_migrate_and_migrator_run_to_serialize_across_schemas() -> TestResult {
    migrate_across_schemas(20261202101200, async |peer| {
        MIGRATOR.run_to(20261202101400, peer).await?;
        let latest: i64 = sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations")
            .fetch_one(peer)
            .await?;
        assert_eq!(latest, 20261202101400);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn online_migrate_and_migrator_undo_serialize_across_schemas() -> TestResult {
    migrate_across_schemas(20261107180001, async |peer| {
        MIGRATOR.undo(peer, 20261107170001).await?;
        let rolled_back: bool = sqlx::query_scalar(
            "SELECT NOT EXISTS (SELECT 1 FROM _sqlx_migrations WHERE version = 20261107180001)",
        )
        .fetch_one(peer)
        .await?;
        assert!(rolled_back);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn online_migrate_and_migrator_run_on_serialize_across_schemas() -> TestResult {
    migrate_across_schemas(20261202101200, async |peer| {
        MIGRATOR.run_on(peer.acquire().await?).await?;
        assert_operations_indexes_installed(peer).await
    })
    .await
}

async fn migrate_while_writing(pool: &PgPool, insert: &'static str) -> TestResult {
    use tokio::time::{Duration, sleep, timeout};

    // Populate the table and then hold a separate writer open. The index
    // operation must wait for it, but a second writer must still get through.
    sqlx::query(insert).execute(pool).await?;
    let mut writer = pool.begin().await?;
    sqlx::query(insert).execute(&mut *writer).await?;
    let writer_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *writer)
        .await?;
    timeout(Duration::from_secs(10), async {
        tokio::try_join!(
            async { Ok::<_, Box<dyn std::error::Error>>(migrate(pool).await?) },
            async {
                while !sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                     WHERE datname = current_database() AND $1 = ANY(pg_blocking_pids(pid)))",
                )
                .bind(writer_pid)
                .fetch_one(pool)
                .await?
                {
                    sleep(Duration::from_millis(10)).await;
                }
                let mut second_writer = pool.begin().await?;
                sqlx::query("SET LOCAL lock_timeout = '1s'")
                    .execute(&mut *second_writer)
                    .await?;
                sqlx::query(insert).execute(&mut *second_writer).await?;
                second_writer.commit().await?;
                writer.commit().await?;
                Ok(())
            },
        )
    })
    .await??;
    Ok(())
}

async fn assert_operations_indexes_installed(pool: &PgPool) -> TestResult {
    let indexes: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_index WHERE indisvalid AND indisready
         AND indexrelid IN ('accounts_operations_created_at'::regclass,
                            'security_events_operations_login_created_at'::regclass)",
    )
    .fetch_one(pool)
    .await?;
    assert_eq!(indexes, 2);
    let recorded: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations WHERE success ORDER BY version")
            .fetch_all(pool)
            .await?;
    let expected: Vec<i64> = MIGRATOR
        .iter()
        .filter(|migration| !migration.migration_type.is_down_migration())
        .map(|migration| migration.version)
        .collect();
    assert_eq!(recorded, expected);
    // The stock SQLx migrator must accept the recorded versions and checksums.
    let stock = sqlx::migrate::Migrator::with_migrations(MIGRATOR.iter().cloned().collect());
    stock.run(pool).await?;
    Ok(())
}

#[tokio::test]
async fn missing_operations_indexes_allow_writes() -> TestResult {
    let (root, pool, database) = create_migration_database().await?;
    let result = async {
        MIGRATOR.run_to(20261202101200, &pool).await?;
        migrate_while_writing(&pool, INSERT_OPERATIONS_ACCOUNT).await?;
        assert_operations_indexes_installed(&pool).await
    }
    .await;
    drop_migration_database(root, pool, database).await?;
    result
}

#[tokio::test]
async fn concurrent_migrators_finish_during_online_index_upgrade() -> TestResult {
    use tokio::time::{Duration, sleep, timeout};

    let (root, pool, database) = create_migration_database().await?;
    let sqlx_pool = PgPoolOptions::new().connect_lazy_with(
        pool.connect_options()
            .as_ref()
            .clone()
            .options([("search_path", "sqlx_upgrade")]),
    );
    let result = async {
        MIGRATOR.run_to(20261202101300, &pool).await?;
        sqlx::query("CREATE SCHEMA sqlx_upgrade")
            .execute(&pool)
            .await?;
        sqlx::query(INSERT_OPERATIONS_ACCOUNT)
            .execute(&pool)
            .await?;
        let mut writer = pool.begin().await?;
        sqlx::query(INSERT_OPERATIONS_LOGIN)
            .execute(&mut *writer)
            .await?;
        let writer_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *writer)
            .await?;

        timeout(Duration::from_secs(10), async {
            tokio::try_join!(
                async { Ok::<_, Box<dyn std::error::Error>>(migrate(&pool).await?) },
                async { Ok::<_, Box<dyn std::error::Error>>(migrate(&pool).await?) },
                async {
                    while !sqlx::query_scalar::<_, bool>(
                        "SELECT EXISTS (SELECT FROM pg_stat_progress_create_index
                         WHERE datname = current_database()
                           AND command = 'CREATE INDEX CONCURRENTLY'
                           AND $1 = ANY(pg_blocking_pids(pid)))",
                    )
                    .bind(writer_pid)
                    .fetch_one(&pool)
                    .await?
                    {
                        sleep(Duration::from_millis(10)).await;
                    }
                    // SQLx uses a database-wide blocking advisory lock even
                    // when migrating an independent schema. Finish that run
                    // before allowing the online index build to continue.
                    sqlx::migrate::Migrator::with_migrations(MIGRATOR.iter().cloned().collect())
                        .run_to(20261105000000, &sqlx_pool)
                        .await?;
                    writer.commit().await?;
                    Ok(())
                },
            )
        })
        .await??;

        // Check the portal runners' work before the stock migrator can apply
        // anything missing. The receipt primary key enforces one row per version.
        let receipts: Vec<(i64, bool)> =
            sqlx::query_as("SELECT version, success FROM _sqlx_migrations ORDER BY version")
                .fetch_all(&pool)
                .await?;
        let expected: Vec<_> = MIGRATOR
            .iter()
            .filter(|migration| !migration.migration_type.is_down_migration())
            .map(|migration| (migration.version, true))
            .collect();
        assert_eq!(receipts, expected);

        let invalid_indexes: Vec<String> = sqlx::query_scalar(
            "SELECT indexrelid::regclass::text FROM pg_index WHERE NOT indisvalid",
        )
        .fetch_all(&pool)
        .await?;
        assert!(
            invalid_indexes.is_empty(),
            "invalid indexes: {invalid_indexes:?}"
        );
        assert_operations_indexes_installed(&pool).await
    }
    .await;
    sqlx_pool.close().await;
    drop_migration_database(root, pool, database).await?;
    result
}

#[tokio::test]
async fn invalid_operations_index_repair_allows_writes() -> TestResult {
    let (root, pool, database) = create_migration_database().await?;
    let result = async {
        MIGRATOR.run_to(20261202101300, &pool).await?;
        sqlx::query(INSERT_OPERATIONS_ACCOUNT)
            .execute(&pool)
            .await?;
        let mut writer = pool.begin().await?;
        sqlx::query(INSERT_OPERATIONS_LOGIN)
            .execute(&mut *writer)
            .await?;

        // PostgreSQL commits the invalid catalog entry before waiting for
        // existing writers. A timeout at that wait simulates an interrupted build.
        let mut build = pool.acquire().await?;
        build.close_on_drop();
        sqlx::query("SET lock_timeout = '250ms'")
            .execute(&mut *build)
            .await?;
        let error = sqlx::query(
            "CREATE INDEX CONCURRENTLY security_events_operations_login_created_at
             ON security_events (created_at) WHERE kind = 'login_succeeded'",
        )
        .execute(&mut *build)
        .await
        .err()
        .ok_or("the first build must time out waiting for the writer")?;
        assert_eq!(
            error.as_database_error().and_then(|e| e.code()).as_deref(),
            Some("55P03")
        );
        build.close().await?;
        writer.commit().await?;
        let valid: bool = sqlx::query_scalar(
            "SELECT indisvalid FROM pg_index
             WHERE indexrelid = 'security_events_operations_login_created_at'::regclass",
        )
        .fetch_one(&pool)
        .await?;
        assert!(!valid);

        migrate_while_writing(&pool, INSERT_OPERATIONS_LOGIN).await?;
        assert_operations_indexes_installed(&pool).await
    }
    .await;
    drop_migration_database(root, pool, database).await?;
    result
}

#[tokio::test]
async fn operations_index_rollout_refuses_different_definition() -> TestResult {
    let (root, pool, database) = create_migration_database().await?;
    let result = async {
        MIGRATOR.run_to(20261202101200, &pool).await?;
        sqlx::query("CREATE INDEX accounts_operations_created_at ON accounts (updated_at)")
            .execute(&pool)
            .await?;
        let error = migrate(&pool)
            .await
            .err()
            .ok_or("a different index definition must be refused")?;
        assert!(
            error
                .to_string()
                .contains("accounts_operations_created_at has a different definition")
        );
        let untouched: bool = sqlx::query_scalar(
            "SELECT pg_get_indexdef('accounts_operations_created_at'::regclass, 1, true) = 'updated_at'
             AND NOT EXISTS (SELECT 1 FROM _sqlx_migrations WHERE version = 20261202101300)",
        )
        .fetch_one(&pool)
        .await?;
        assert!(untouched);
        Ok(())
    }
    .await;
    drop_migration_database(root, pool, database).await?;
    result
}

#[tokio::test]
async fn all_migrations_apply_to_an_empty_database() -> TestResult {
    let (root, pool, database) = create_migration_database().await?;
    let result = migrate(&pool).await;
    drop_migration_database(root, pool, database).await?;
    result?;
    Ok(())
}

#[tokio::test]
async fn pending_refund_upgrade_keeps_predecessor_worker_compatible_on_retry() -> TestResult {
    let (root, pool, database) = create_migration_database().await?;
    let result = upgrade_pending_refunds(&pool).await;
    drop_migration_database(root, pool, database).await?;
    result
}

async fn upgrade_pending_refunds(pool: &PgPool) -> TestResult {
    MIGRATOR.run_to(20261205042000, pool).await?;
    let mut predecessor = pool.acquire().await?;
    let predecessor_read = "SELECT refund_id,charge_id FROM stripe_reconciliation_pending_refunds
                            WHERE environment=$1 AND merchant=$2 ORDER BY refund_id";
    let predecessor_write = "INSERT INTO stripe_reconciliation_pending_refunds
                             (environment,merchant,refund_id,charge_id)
                             VALUES ('stripe:testing','acct_fixture',$1,'ch_original')
                             ON CONFLICT DO NOTHING";
    sqlx::query(predecessor_write)
        .bind("re_older")
        .execute(&mut *predecessor)
        .await?;
    let older: (String, String) = sqlx::query_as(predecessor_read)
        .bind("stripe:testing")
        .bind("acct_fixture")
        .fetch_one(&mut *predecessor)
        .await?;
    // Force a failure after the rename. The separate worker connection must
    // still see the old schema and keep its prepared statements usable.
    sqlx::query(
        "ALTER TABLE _sqlx_migrations ADD CONSTRAINT fail_after_refund_rename
         CHECK (version <> 20261220121800)",
    )
    .execute(pool)
    .await?;
    let failed = migrate(pool).await;
    let after_failure: (String, String) = sqlx::query_as(predecessor_read)
        .bind("stripe:testing")
        .bind("acct_fixture")
        .fetch_one(&mut *predecessor)
        .await?;
    assert_eq!(after_failure, older);
    assert!(
        matches!(
            &failed,
            Err(sqlx::migrate::MigrateError::Execute(sqlx::Error::Database(error)))
                if error.constraint() == Some("fail_after_refund_rename")
        ),
        "{failed:?}"
    );
    sqlx::query("ALTER TABLE _sqlx_migrations DROP CONSTRAINT fail_after_refund_rename")
        .execute(pool)
        .await?;
    migrate(pool).await?;
    sqlx::query(predecessor_write)
        .bind("re_rollback")
        .execute(&mut *predecessor)
        .await?;
    let current_write = "INSERT INTO stripe_reconciliation_pending_refunds AS pending
                         (environment,merchant,refund_id,capture_id,last_checked)
                         VALUES ('stripe:testing','acct_fixture',$1,'ch_current',clock_timestamp())
                         ON CONFLICT (environment,merchant,refund_id)
                         DO UPDATE SET last_checked=EXCLUDED.last_checked
                         WHERE pending.capture_id=EXCLUDED.capture_id";
    for (id, expected) in [("re_current", 1), ("re_older", 0), ("re_current", 1)] {
        let written = sqlx::query(current_write).bind(id).execute(pool).await?;
        assert_eq!(written.rows_affected(), expected);
    }
    let predecessor_rows: Vec<(String, String)> = sqlx::query_as(predecessor_read)
        .bind("stripe:testing")
        .bind("acct_fixture")
        .fetch_all(&mut *predecessor)
        .await?;
    let current_rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT refund_id,capture_id FROM stripe_reconciliation_pending_refunds
         WHERE environment='stripe:testing' AND merchant='acct_fixture' ORDER BY refund_id",
    )
    .fetch_all(pool)
    .await?;
    assert_eq!(
        current_rows,
        [
            ("re_current".into(), "ch_current".into()),
            older,
            ("re_rollback".into(), "ch_original".into()),
        ]
    );
    assert_eq!(predecessor_rows, current_rows);

    let conflicting_binding = sqlx::query(
        "INSERT INTO stripe_reconciliation_pending_refunds
            (environment,merchant,refund_id,charge_id,capture_id)
         VALUES ('stripe:testing','acct_fixture','re_bad','ch_first','ch_second')",
    )
    .execute(pool)
    .await;
    assert!(matches!(
        conflicting_binding,
        Err(sqlx::Error::Database(error)) if error.code().as_deref() == Some("23514")
    ));
    Ok(())
}

#[tokio::test]
async fn pending_refund_upgrade_backfills_an_already_renamed_snapshot() -> TestResult {
    let (root, pool, database) = create_migration_database().await?;
    let result = backfill_pending_refunds(&pool).await;
    drop_migration_database(root, pool, database).await?;
    result
}

async fn backfill_pending_refunds(pool: &PgPool) -> TestResult {
    MIGRATOR.run_to(20261205043000, pool).await?;
    sqlx::query(
        "INSERT INTO stripe_reconciliation_pending_refunds
            (environment,merchant,refund_id,capture_id)
         VALUES ('stripe:testing','acct_fixture','re_restored','ch_restored')",
    )
    .execute(pool)
    .await?;
    migrate(pool).await?;
    let binding: (String, String) = sqlx::query_as(
        "SELECT charge_id,capture_id FROM stripe_reconciliation_pending_refunds
         WHERE environment='stripe:testing' AND merchant='acct_fixture' AND refund_id='re_restored'",
    )
    .fetch_one(pool)
    .await?;
    assert_eq!(binding, ("ch_restored".into(), "ch_restored".into()));
    Ok(())
}

#[tokio::test]
async fn all_migrations_apply_with_existing_purchase_reversals() -> TestResult {
    let (root, pool, database) = create_migration_database().await?;
    let result = migrate_with_reversals(&pool).await;
    drop_migration_database(root, pool, database).await?;
    result
}

async fn seed_legacy_display_names(pool: &PgPool) -> TestResult {
    MIGRATOR.run_to(20261202102800, pool).await?;
    sqlx::query(
        "INSERT INTO accounts(email,password_hash,status,locale,display_name,profile_display_name)
         VALUES ('kept@example.test','fixture','active','en','Original',''),
                ('panel@example.test','fixture','active','pl','Former','Żółty Lis'),
                ('blank@example.test','fixture','active','en','Cleared by owner',''),
                ('staff@example.test','fixture','active','en','Newer staff edit','Earlier profile edit'),
                ('closed@example.test','fixture','closed','en','Canonical residue','Panel residue')",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO audit_log(actor,action,target,before,after,request_id)
         SELECT id,'account.profile.updated',id::text,'{}','{\"has_display_name\":false}',uuidv7()
         FROM accounts WHERE email='blank@example.test'",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO audit_log(actor,action,target,before,after,request_id,created_at)
         SELECT id,'account.profile.updated',id::text,'{}'::jsonb,'{\"has_display_name\":true}'::jsonb,uuidv7(),now()-interval '1 day'
         FROM accounts WHERE email='staff@example.test'
         UNION ALL
         SELECT uuidv7(),'players.account.edited',id::text,'{}'::jsonb,'{\"field\":\"display-name\"}'::jsonb,uuidv7(),now()
         FROM accounts WHERE email='staff@example.test'",
    )
    .execute(pool)
    .await?;
    Ok(())
}

#[tokio::test]
async fn display_name_upgrade_requires_reconciliation_of_ambiguous_edits() -> TestResult {
    let (root, pool, database) = create_migration_database().await?;
    seed_legacy_display_names(&pool).await?;
    let Err(error) = migrate(&pool).await else {
        return Err("audit start times cannot order staff and owner edits".into());
    };
    assert!(error.to_string().contains("display-name reconciliation"));
    sqlx::query(
        "UPDATE account_display_name_reconciliation SET choice='account' WHERE choice IS NULL",
    )
    .execute(&pool)
    .await?;
    migrate(&pool).await?;
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT display_name,profile_display_name FROM accounts ORDER BY email")
            .fetch_all(&pool)
            .await?;
    assert_eq!(
        rows,
        ["", "", "Original", "Żółty Lis", "Newer staff edit"]
            .map(|name| (name.to_owned(), name.to_owned()))
    );
    drop_migration_database(root, pool, database).await
}

#[tokio::test]
async fn display_name_upgrade_preserves_edits_and_erases_closed_accounts() -> TestResult {
    let (root, pool, database) = create_migration_database().await?;
    seed_legacy_display_names(&pool).await?;
    MIGRATOR.run_to(20261202102900, &pool).await?;
    let names = || {
        sqlx::query_as::<_, (String, String)>(
            "SELECT display_name,profile_display_name FROM accounts ORDER BY email",
        )
        .fetch_all(&pool)
    };
    assert_eq!(
        names().await?,
        ["", "", "Original", "Żółty Lis", "Newer staff edit"]
            .map(|name| (name.to_owned(), String::new()))
    );

    let staff_name = "ą".repeat(80);
    sqlx::query("UPDATE accounts SET display_name=$1 WHERE email='staff@example.test'")
        .bind(&staff_name)
        .execute(&pool)
        .await?;
    migrate(&pool).await?;
    assert_eq!(
        names().await?,
        ["", "", "Original", "Żółty Lis", &staff_name]
            .map(|name| (name.to_owned(), name.to_owned()))
    );

    for name in ["ę".repeat(80), String::new()] {
        let row: (String, String) = sqlx::query_as(
            "UPDATE accounts SET display_name=$1 WHERE email='staff@example.test'
             RETURNING display_name,profile_display_name",
        )
        .bind(&name)
        .fetch_one(&pool)
        .await?;
        assert_eq!(row, (name.clone(), name));
    }
    drop_migration_database(root, pool, database).await
}

async fn migrate_with_reversals(pool: &PgPool) -> TestResult {
    MIGRATOR.run_to(20261129190000, pool).await?;

    let payer: sqlx::types::Uuid = sqlx::query_scalar("SELECT uuidv7()")
        .fetch_one(pool)
        .await?;
    // Full recovery can combine a payer debit and Bazaar allocation, including
    // when a seller shortfall still requires review (held).
    let reversals = [
        ("debited", 60_i64, 40_i64),
        ("fenced", 0, 0),
        ("held", 60, 40),
    ];
    for (outcome, debited, allocated) in reversals {
        sqlx::query(
            "WITH quote AS (
                INSERT INTO coin_purchase_quotes
                    (id,payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at)
                VALUES (uuidv7(),$1,uuidv7(),100,100,'EUR',2,'testing',now())
                RETURNING id,package_id
            ), purchase AS (
                INSERT INTO coin_purchase_orders
                    (id,payer_account_id,request_id,quote_id,package_id,coins,minor_units,currency,
                     exponent,environment,payment_intent_id,state,code)
                SELECT uuidv7(),$1,uuidv7(),id,package_id,100,100,'EUR',2,'testing',uuidv7(),'processing','test'
                FROM quote RETURNING id
            )
            INSERT INTO coin_purchase_reversals
                (id,order_id,payer_account_id,kind,provider,provider_event_id,coins,debited,bazaar_allocated,outcome)
            SELECT uuidv7(),id,$1,'chargeback','test',id::text,100,$2,$3,$4 FROM purchase",
        )
        .bind(payer)
        .bind(debited)
        .bind(allocated)
        .bind(outcome)
        .execute(pool)
        .await?;
    }

    migrate(pool).await?;
    let remaining: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT outcome,debited,bazaar_allocated FROM coin_purchase_reversals ORDER BY outcome",
    )
    .fetch_all(pool)
    .await?;
    let expected =
        reversals.map(|(outcome, debited, allocated)| (outcome.to_owned(), debited, allocated));
    assert_eq!(remaining, expected);
    Ok(())
}

#[tokio::test]
async fn staff_invite_upgrade_preserves_the_outbox_claim_fence()
-> Result<(), Box<dyn std::error::Error>> {
    let (root, pool, database) = create_migration_database().await?;
    let result = assert_staff_invite_upgrade_preserves_the_outbox_claim_fence(&pool).await;
    drop_migration_database(root, pool, database).await?;
    result
}

async fn assert_staff_invite_upgrade_preserves_the_outbox_claim_fence(pool: &PgPool) -> TestResult {
    use oteryn_db::outbox;
    use sqlx::types::Uuid;

    MIGRATOR.run_to(20261202100200, pool).await?;
    let invite: Uuid = sqlx::query_scalar(
        "WITH issuer AS (
            INSERT INTO accounts(id,email,password_hash,status,locale)
            VALUES(uuidv7(),'invite-issuer@example.invalid','test-only','active','en') RETURNING id
         )
         INSERT INTO staff_invites(id,email,role_ids,invited_by,token_hash,locale,created_at,expires_at)
         SELECT uuidv7(),'invitee@example.invalid',ARRAY[r.id],issuer.id,
                sha256('test-only'::bytea),'en',now(),now()+interval '48 hours'
         FROM issuer CROSS JOIN roles r WHERE r.key='platform_admin' RETURNING id",
    )
    .fetch_one(pool)
    .await?;
    let mut tx = pool.begin().await?;
    let job = outbox::enqueue(
        &mut tx,
        "email.staff-invite",
        "{}",
        &invite.to_string(),
        sqlx::types::time::OffsetDateTime::now_utc(),
        5,
    )
    .await?;
    tx.commit().await?;
    // Use the pre-upgrade claim SQL against the pre-upgrade schema.
    let (id, kind, payload, attempts) = sqlx::query_as(
        "UPDATE outbox SET state='running',attempts=attempts+1,
                    leased_until=now()+interval '1 hour',updated_at=now()
         WHERE id=$1 AND state='pending' AND run_after<=now()
         RETURNING id,kind,payload::text,attempts",
    )
    .bind(job)
    .fetch_one(pool)
    .await?;
    let old = outbox::Job {
        id,
        kind,
        payload,
        attempts,
    };
    assert_eq!(old.attempts, 1);

    MIGRATOR.run_to(20261202100300, pool).await?;
    let rescheduled: (String, i32, bool, bool) = sqlx::query_as(
        "SELECT o.state,o.attempts,o.leased_until IS NULL,o.run_after=i.expires_at
         FROM outbox o JOIN staff_invites i ON o.idempotency_key=i.id::text WHERE o.id=$1",
    )
    .bind(job)
    .fetch_one(pool)
    .await?;
    assert_eq!(rescheduled, ("pending".into(), old.attempts, true, true));

    // The current worker records scheduled completions using the newer schema.
    MIGRATOR.run_to(20261202101500, pool).await?;

    // Model the queue wake-up performed in the invitation approval transaction.
    sqlx::query("UPDATE outbox SET run_after=clock_timestamp() WHERE id=$1")
        .bind(job)
        .execute(pool)
        .await?;
    oteryn_db::migrate(pool).await?;
    let columns: (i32, Option<i32>, Option<i32>) = sqlx::query_as(
        "SELECT mail_attempts_credited,mail_delivery_attempt,mail_wake_attempt FROM outbox WHERE id=$1",
    )
    .bind(job)
    .fetch_one(pool)
    .await?;
    assert_eq!(columns, (0, None, None));

    let current = outbox::claim(pool, 64, 3600)
        .await?
        .into_iter()
        .find(|claim| claim.id == job)
        .ok_or("outbox did not return the approved invite claim")?;
    assert_eq!(current.attempts, old.attempts + 1);
    assert!(!outbox::renew(pool, &old, 3600).await?);
    assert!(!outbox::finish(pool, &old, None, false).await?);
    assert!(outbox::finish(pool, &current, None, false).await?);
    Ok(())
}

#[tokio::test]
async fn delivery_dispatch_migration_rerun() -> TestResult {
    let (root, pool, database) = create_migration_database().await?;
    let result = async {
        migrate(&pool).await?;
        migrate(&pool).await?;
        let installed: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM _sqlx_migrations WHERE version=20261208120000 AND success",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(installed, 1);
        Ok(())
    }
    .await;
    drop_migration_database(root, pool, database).await?;
    result
}

#[tokio::test]
async fn fixture_cleanup_drops_platform_and_entitlement_schemas()
-> Result<(), Box<dyn std::error::Error>> {
    use oteryn_db::test_support::{create_fixture_schema, drop_fixture_schema};

    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let root = PgPool::connect(&url).await?;
    let schema = format!("fixture_cleanup_{}", sqlx::types::Uuid::now_v7().simple());
    create_fixture_schema(&root, &schema).await?;
    let options = url
        .parse::<PgConnectOptions>()?
        .options([("search_path", &schema)]);
    let fixture = PgPool::connect_with(options).await?;
    let migration = migrate(&fixture).await;
    fixture.close().await;

    let count_schemas = || {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM pg_catalog.pg_namespace
             WHERE nspname IN ($1, 'entitlement_' || md5($1))",
        )
        .bind(&schema)
        .fetch_one(&root)
    };
    let before = count_schemas().await;
    drop_fixture_schema(&root, &schema).await?;
    migration?;
    assert_eq!(before?, 2);
    assert_eq!(count_schemas().await?, 0);
    Ok(())
}
