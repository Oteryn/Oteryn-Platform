//! Guards the embedded migration set. sqlx keys applied migrations by their
//! numeric version, so two files with the same version prefix make
//! `migrate run` fail on a real database even though everything compiles.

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
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    Ok(())
}

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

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
         CHECK (version <> 20261205043001)",
    )
    .execute(pool)
    .await?;
    let failed = migrate(pool).await;
    assert!(
        matches!(
            &failed,
            Err(sqlx::migrate::MigrateError::Execute(sqlx::Error::Database(error)))
                if error.constraint() == Some("fail_after_refund_rename")
        ),
        "{failed:?}"
    );
    let after_failure: (String, String) = sqlx::query_as(predecessor_read)
        .bind("stripe:testing")
        .bind("acct_fixture")
        .fetch_one(&mut *predecessor)
        .await?;
    assert_eq!(after_failure, older);

    sqlx::query("ALTER TABLE _sqlx_migrations DROP CONSTRAINT fail_after_refund_rename")
        .execute(pool)
        .await?;
    migrate(pool).await?;
    sqlx::query(predecessor_write)
        .bind("re_rollback")
        .execute(&mut *predecessor)
        .await?;
    let current_write = "INSERT INTO stripe_reconciliation_pending_refunds
                         (environment,merchant,refund_id,capture_id)
                         VALUES ('stripe:testing','acct_fixture',$1,'ch_current')
                         ON CONFLICT DO NOTHING";
    for id in ["re_current", "re_older", "re_current"] {
        sqlx::query(current_write).bind(id).execute(pool).await?;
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
