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
        let result = MIGRATOR.run(&mut *connection).await;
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
async fn all_migrations_apply_with_existing_purchase_reversals() -> TestResult {
    let (root, pool, database) = create_migration_database().await?;
    let result = migrate_with_reversals(&pool).await;
    drop_migration_database(root, pool, database).await?;
    result
}

#[tokio::test]
async fn display_name_upgrade_preserves_edits_and_erases_closed_accounts() -> TestResult {
    let (root, pool, database) = create_migration_database().await?;
    MIGRATOR.run_to(20261202102800, &pool).await?;
    sqlx::query(
        "INSERT INTO accounts(email,password_hash,status,locale,display_name,profile_display_name)
         VALUES ('kept@example.test','fixture','active','en','Original',''),
                ('panel@example.test','fixture','active','pl','Former','Żółty Lis'),
                ('blank@example.test','fixture','active','en','Cleared by owner',''),
                ('staff@example.test','fixture','active','en','Newer staff edit','Earlier profile edit'),
                ('closed@example.test','fixture','closed','en','Canonical residue','Panel residue')",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO audit_log(actor,action,target,before,after,request_id)
         SELECT id,'account.profile.updated',id::text,'{}','{\"has_display_name\":false}',uuidv7()
         FROM accounts WHERE email='blank@example.test'",
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO audit_log(actor,action,target,before,after,request_id,created_at)
         SELECT id,'account.profile.updated',id::text,'{}'::jsonb,'{\"has_display_name\":true}'::jsonb,uuidv7(),now()-interval '1 day'
         FROM accounts WHERE email='staff@example.test'
         UNION ALL
         SELECT uuidv7(),'players.account.edited',id::text,'{}'::jsonb,'{\"field\":\"display-name\"}'::jsonb,uuidv7(),now()
         FROM accounts WHERE email='staff@example.test'",
    )
    .execute(&pool)
    .await?;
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

#[tokio::test]
async fn display_name_sync_preserves_preupgrade_rollback_edits() -> TestResult {
    let (root, pool, database) = create_migration_database().await?;
    let result = async {
        MIGRATOR.run_to(20261202102900, &pool).await?;
        sqlx::query(
            "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at,display_name)
             VALUES ('owner@example.test','fixture','active','pl',now(),'Old name'),
                    ('clear@example.test','fixture','active','en',now(),'Old name'),
                    ('staff@example.test','fixture','active','en',now(),'Old name'),
                    ('untouched@example.test','fixture','active','en',now(),'Canonical only'),
                    ('closed@example.test','fixture','closed','en',NULL,'Closed residue')",
        )
        .execute(&pool)
        .await?;

        // The historical owner POST writes the legacy column and audit row in one transaction.
        for (email, name, had_name) in [
            ("owner@example.test", "New name", false),
            ("clear@example.test", "Temporary name", false),
            ("clear@example.test", "", true),
            ("staff@example.test", "Earlier owner edit", false),
        ] {
            let mut tx = pool.begin().await?;
            let id: sqlx::types::Uuid = sqlx::query_scalar(
                "UPDATE accounts SET profile_display_name=$2,updated_at=clock_timestamp()
                 WHERE email=$1 RETURNING id",
            )
            .bind(email)
            .bind(name)
            .fetch_one(&mut *tx)
            .await?;
            sqlx::query(
                "INSERT INTO audit_log(actor,action,target,before,after,request_id)
                 VALUES ($1,'account.profile.updated',$1::uuid::text,
                         jsonb_build_object('has_display_name',$2::boolean),
                         jsonb_build_object('has_display_name',$3::boolean),uuidv7())",
            )
            .bind(id)
            .bind(had_name)
            .bind(!name.is_empty())
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
        }
        sqlx::query(
            "WITH edited AS (
                 UPDATE accounts SET display_name='Later staff edit' WHERE email='staff@example.test'
                 RETURNING id
             )
             INSERT INTO audit_log(action,target,before,after,request_id)
             SELECT 'players.account.edited',id::text,'{}','{\"field\":\"display-name\"}',uuidv7()
             FROM edited",
        )
        .execute(&pool)
        .await?;

        // Fail the mirror DDL after reconciliation. A retry must see the same
        // divergent input and be able to apply the pending migrations.
        sqlx::query(
            "ALTER TABLE accounts RENAME CONSTRAINT accounts_profile_display_name_check
             TO rollback_test_profile_display_name_check",
        )
        .execute(&pool)
        .await?;
        assert!(matches!(
            migrate(&pool).await,
            Err(sqlx::migrate::MigrateError::ExecuteMigration(_, 20261207100160))
        ));
        let owner: (String, String) = sqlx::query_as(
            "SELECT display_name,profile_display_name FROM accounts WHERE email='owner@example.test'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(owner, ("Old name".to_owned(), "New name".to_owned()));
        assert!(!sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM _sqlx_migrations WHERE version IN (20261207100160, 20261208100390, 20261209100180))",
        )
        .fetch_one(&pool)
        .await?);
        sqlx::query(
            "ALTER TABLE accounts RENAME CONSTRAINT rollback_test_profile_display_name_check
             TO accounts_profile_display_name_check",
        )
        .execute(&pool)
        .await?;

        let expected = ["", "", "New name", "Later staff edit", "Canonical only"]
            .map(|name| (name.to_owned(), name.to_owned()));
        for _ in 0..2 {
            let reopened = PgPoolOptions::new().connect_lazy_with((*pool.connect_options()).clone());
            migrate(&reopened).await?;
            let names: Vec<(String, String)> = sqlx::query_as(
                "SELECT display_name,profile_display_name FROM accounts ORDER BY email",
            )
            .fetch_all(&reopened)
            .await?;
            assert_eq!(names, expected);
            reopened.close().await;
        }
        Ok(())
    }
    .await;
    result.and(drop_migration_database(root, pool, database).await)
}

#[tokio::test]
async fn display_name_sync_retains_ambiguous_owner_saves() -> TestResult {
    let (root, pool, database) = create_migration_database().await?;
    let result = async {
        MIGRATOR.run_to(20261202102900, &pool).await?;
        for (locale, rollback_name, canonical_name) in [
            ("en", "Rollback save", "Restored save"),
            ("pl", "Żółty Lis", "Biały Wilk"),
        ] {
            let id: sqlx::types::Uuid = sqlx::query_scalar(
                "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at,display_name)
                 VALUES ($1,'fixture','active',$2,now(),'Before rollback') RETURNING id",
            )
            .bind(format!("{locale}@example.test"))
            .bind(locale)
            .fetch_one(&pool)
            .await?;

            // Reproduce the committed writes of the legacy POST and then the
            // restored canonical-only POST. Both record the same audit action.
            for (update, name, had_name) in [
                (
                    "UPDATE accounts SET profile_display_name=$2,updated_at=clock_timestamp() WHERE id=$1",
                    rollback_name,
                    false,
                ),
                (
                    "UPDATE accounts SET display_name=$2,updated_at=clock_timestamp() WHERE id=$1",
                    canonical_name,
                    true,
                ),
            ] {
                let mut tx = pool.begin().await?;
                sqlx::query(AssertSqlSafe(update))
                    .bind(id)
                    .bind(name)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query(
                    "INSERT INTO audit_log(actor,action,target,before,after,request_id)
                     VALUES ($1,'account.profile.updated',$1::uuid::text,
                             jsonb_build_object('has_display_name',$2::boolean),
                             '{\"has_display_name\":true}',uuidv7())",
                )
                .bind(id)
                .bind(had_name)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
            }
        }

        migrate(&pool).await?;
        let reopened = PgPoolOptions::new().connect_lazy_with((*pool.connect_options()).clone());
        migrate(&reopened).await?;
        let names: Vec<(String, String, Option<String>)> = sqlx::query_as(
            "SELECT display_name,profile_display_name,to_jsonb(a)->>'display_name_before_mirroring'
             FROM accounts a ORDER BY locale",
        )
        .fetch_all(&reopened)
        .await?;
        assert_eq!(
            names,
            [
                ("Rollback save", "Restored save"),
                ("Żółty Lis", "Biały Wilk"),
            ]
            .map(|(legacy, canonical)| (legacy.into(), legacy.into(), Some(canonical.into())))
        );

        // Both an explicit replacement (including a clear) and account
        // closure must remove the candidate.
        sqlx::query("UPDATE accounts SET profile_display_name='' WHERE locale='en'")
            .execute(&reopened)
            .await?;
        sqlx::query("UPDATE accounts SET status='closed' WHERE locale='pl'")
            .execute(&reopened)
            .await?;
        let remaining: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM accounts
             WHERE display_name<>'' OR profile_display_name<>'' OR display_name_before_mirroring IS NOT NULL",
        )
        .fetch_one(&reopened)
        .await?;
        assert_eq!(remaining, 0);
        reopened.close().await;
        Ok(())
    }
    .await;
    result.and(drop_migration_database(root, pool, database).await)
}

#[tokio::test]
async fn first_display_name_cutover_uses_locked_write_order_and_retains_ties() -> TestResult {
    let (root, pool, database) = create_migration_database().await?;
    let result = async {
        use sqlx::types::Uuid;
        MIGRATOR.run_to(20261202102800, &pool).await?;
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale,display_name)
             VALUES ('ordered@example.test','fixture','active','en','Original') RETURNING id",
        )
        .fetch_one(&pool)
        .await?;
        let mut staff = pool.begin().await?;
        // Staff's transaction begins first, but the legacy POST writes and commits
        // under the account lock before staff acquires it.
        let _: bool = sqlx::query_scalar("SELECT now() <= clock_timestamp()")
            .fetch_one(&mut *staff)
            .await?;
        sqlx::query("SELECT pg_sleep(0.005)").execute(&pool).await?;
        let mut owner = pool.begin().await?;
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
            .bind(id).fetch_one(&mut *owner).await?;
        sqlx::query("UPDATE accounts SET profile_display_name='Owner first',updated_at=clock_timestamp() WHERE id=$1")
            .bind(id).execute(&mut *owner).await?;
        sqlx::query(
            "INSERT INTO audit_log(actor,action,target,before,after,request_id)
             VALUES($1,'account.profile.updated',$1::uuid::text,'{}','{\"has_display_name\":true}',uuidv7())",
        ).bind(id).execute(&mut *owner).await?;
        owner.commit().await?;
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
            .bind(id).fetch_one(&mut *staff).await?;
        sqlx::query("UPDATE accounts SET display_name='Staff last',updated_at=now() WHERE id=$1")
            .bind(id).execute(&mut *staff).await?;
        sqlx::query(
            "INSERT INTO audit_log(action,target,before,after,request_id)
             VALUES('players.account.edited',$1::uuid::text,'{}','{\"field\":\"display-name\"}',uuidv7())",
        ).bind(id).execute(&mut *staff).await?;
        staff.commit().await?;
        assert!(sqlx::query_scalar::<_, bool>(
            "SELECT s.created_at < o.created_at AND s.id > o.id
             FROM audit_log s JOIN audit_log o USING(target)
             WHERE s.action='players.account.edited' AND o.action='account.profile.updated'
               AND s.target=$1::uuid::text",
        ).bind(id).fetch_one(&pool).await?);

        sqlx::raw_sql(
            "INSERT INTO accounts(email,password_hash,status,locale,display_name,profile_display_name)
             VALUES ('tie@example.test','fixture','active','pl','Staff candidate','Owner candidate');
             INSERT INTO audit_log(id,actor,action,target,before,after,request_id)
             SELECT '01997ee4-f5af-7f49-8000-000000000001',id,'account.profile.updated',id::text,
                    '{}','{\"has_display_name\":true}',uuidv7()
             FROM accounts WHERE email='tie@example.test';
             INSERT INTO audit_log(id,action,target,before,after,request_id)
             SELECT '01997ee4-f5af-7f49-8000-000000000002','players.account.edited',id::text,
                    '{}','{\"field\":\"display-name\"}',uuidv7()
             FROM accounts WHERE email='tie@example.test'",
        ).execute(&pool).await?;
        sqlx::query(
            "ALTER TABLE accounts RENAME CONSTRAINT accounts_profile_display_name_check TO test_pre_cutover_check",
        ).execute(&pool).await?;
        assert!(matches!(
            migrate(&pool).await,
            Err(sqlx::migrate::MigrateError::ExecuteMigration(_, 20261207100160))
        ));
        let untouched: (String, String) = sqlx::query_as(
            "SELECT display_name,profile_display_name FROM accounts WHERE id=$1",
        ).bind(id).fetch_one(&pool).await?;
        assert_eq!(untouched, ("Staff last".into(), "Owner first".into()));
        sqlx::query(
            "ALTER TABLE accounts RENAME CONSTRAINT test_pre_cutover_check TO accounts_profile_display_name_check",
        ).execute(&pool).await?;
        migrate(&pool).await?;
        let names: Vec<(String, String, Option<String>)> = sqlx::query_as(
            "SELECT display_name,profile_display_name,display_name_before_mirroring FROM accounts ORDER BY email",
        ).fetch_all(&pool).await?;
        assert_eq!(names, vec![
            ("Staff last".into(), "Staff last".into(), None),
            ("Staff candidate".into(), "Staff candidate".into(), Some("Owner candidate".into())),
        ]);
        Ok(())
    }.await;
    result.and(drop_migration_database(root, pool, database).await)
}

#[tokio::test]
async fn mirrored_upgrade_recovers_from_pre_mirror_snapshot_once() -> TestResult {
    use sqlx::migrate::Migrate;
    let (root, pool, database) = create_migration_database().await?;
    let result = async {
        MIGRATOR.run_to(20261202103000, &pool).await?;
        sqlx::query(
            "INSERT INTO accounts(email,password_hash,status,locale,display_name,profile_display_name)
             VALUES ('recover@example.test','fixture','active','pl','Restored save','Rollback save'),
                    ('updated@example.test','fixture','active','en','Restored save','Rollback save'),
                    ('closed@example.test','fixture','active','en','Restored save','Rollback save')",
        ).execute(&pool).await?;
        // Capture exactly the columns read on the isolated pre-mirror restore.
        let snapshot: Vec<(sqlx::types::Uuid, String, String)> = sqlx::query_as(
            "SELECT id,display_name,profile_display_name FROM accounts ORDER BY email",
        ).fetch_all(&pool).await?;
        // r4 ran reconciliation before mirroring in the same transaction.
        let mut tx = pool.begin().await?;
        for version in [20261208100390, 20261207100160] {
            let migration = MIGRATOR.iter().find(|m| m.version == version).ok_or("missing r4 migration")?;
            tx.apply(&MIGRATOR.table_name, migration).await?;
        }
        tx.commit().await?;
        MIGRATOR.run_to(20261209100180, &pool).await?;
        let before: (String, Option<String>) = sqlx::query_as(
            "SELECT display_name,display_name_before_mirroring FROM accounts WHERE email='recover@example.test'",
        ).fetch_one(&pool).await?;
        assert_eq!(before, ("Rollback save".into(), None));
        migrate(&pool).await?;
        assert!(!sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (
                SELECT FROM pg_proc p CROSS JOIN LATERAL aclexplode(p.proacl) a
                WHERE p.oid = 'recover_account_display_name_conflict(uuid,bigint,text,text)'::regprocedure
                  AND a.grantee = 0 AND a.privilege_type = 'EXECUTE'
             )",
        ).fetch_one(&pool).await?);
        let recover = |index: usize| {
            let (id, canonical, legacy) = &snapshot[index];
            sqlx::query_scalar::<_, bool>(
                "SELECT recover_account_display_name_conflict($1,20261207100160,$2,$3)",
            ).bind(id).bind(canonical).bind(legacy).fetch_one(&pool)
        };
        sqlx::raw_sql(
            "UPDATE accounts SET status='closed' WHERE email='closed@example.test';
             UPDATE accounts SET display_name='A later save' WHERE email='updated@example.test';
             UPDATE accounts SET display_name='Rollback save' WHERE email='updated@example.test';
             INSERT INTO audit_log(actor,action,target,before,after,request_id)
             SELECT id,'account.profile.updated',id::text,'{\"has_display_name\":true}',
                    '{\"has_display_name\":true}',uuidv7()
             FROM accounts WHERE email='updated@example.test'",
        ).execute(&pool).await?;
        assert!(!recover(0).await?, "closed account");
        assert!(!recover(2).await?, "later save even when the live name matches");
        assert!(!sqlx::query_scalar::<_, bool>(
            "SELECT recover_account_display_name_conflict($1,20261207100160,repeat('x',81),'Rollback save')",
        ).bind(snapshot[1].0).fetch_one(&pool).await?);
        let (first, second) = tokio::join!(recover(1), recover(1));
        assert_ne!(first?, second?, "exactly one concurrent recovery succeeds");
        let read = || sqlx::query_as::<_, (String, Option<String>)>(
            "SELECT display_name,display_name_before_mirroring FROM accounts WHERE email='recover@example.test'",
        ).fetch_one(&pool);
        assert_eq!(read().await?, ("Rollback save".into(), Some("Restored save".into())));
        assert!(!recover(1).await?);
        sqlx::query("UPDATE accounts SET profile_display_name='' WHERE email='recover@example.test'")
            .execute(&pool).await?;
        assert_eq!(read().await?, (String::new(), None));
        sqlx::query("UPDATE accounts SET profile_display_name='Rollback save' WHERE email='recover@example.test'")
            .execute(&pool).await?;
        assert!(!recover(1).await?, "a retired candidate cannot be reintroduced");
        assert_eq!(read().await?, ("Rollback save".into(), None));
        let receipts: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_log WHERE action='account.display_name.recovered' AND target=$1",
        ).bind(snapshot[1].0.to_string()).fetch_one(&pool).await?;
        assert_eq!(receipts, 1);
        Ok(())
    }.await;
    result.and(drop_migration_database(root, pool, database).await)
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
    use oteryn_db::{MIGRATOR, outbox};
    use sqlx::{AssertSqlSafe, PgPool, postgres::PgPoolOptions, types::Uuid};

    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let root = PgPool::connect(&url).await?;
    let schema = format!("invite_claim_{}", Uuid::now_v7().simple());
    let create: String =
        sqlx::query_scalar("SELECT pg_catalog.format('CREATE SCHEMA %I',$1::text)")
            .bind(&schema)
            .fetch_one(&root)
            .await?;
    sqlx::query(AssertSqlSafe(create)).execute(&root).await?;
    let search_path = schema.clone();
    let pool = PgPoolOptions::new()
        .after_connect(move |conn, _| {
            let path = search_path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(path)
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;

    MIGRATOR.run_to(20261202100200, &pool).await?;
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
    .fetch_one(&pool)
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
    let old = outbox::claim(&pool, 64, 3600)
        .await?
        .into_iter()
        .find(|claim| claim.id == job)
        .ok_or("outbox did not return the original invite claim")?;
    assert_eq!(old.attempts, 1);

    MIGRATOR.run_to(20261202100300, &pool).await?;
    let rescheduled: (String, i32, bool, bool) = sqlx::query_as(
        "SELECT o.state,o.attempts,o.leased_until IS NULL,o.run_after=i.expires_at
         FROM outbox o JOIN staff_invites i ON o.idempotency_key=i.id::text WHERE o.id=$1",
    )
    .bind(job)
    .fetch_one(&pool)
    .await?;
    assert_eq!(rescheduled, ("pending".into(), old.attempts, true, true));

    // Model the queue wake-up performed in the invitation approval transaction.
    sqlx::query("UPDATE outbox SET run_after=clock_timestamp() WHERE id=$1")
        .bind(job)
        .execute(&pool)
        .await?;
    let current = outbox::claim(&pool, 64, 3600)
        .await?
        .into_iter()
        .find(|claim| claim.id == job)
        .ok_or("outbox did not return the approved invite claim")?;
    assert_eq!(current.attempts, old.attempts + 1);
    assert!(!outbox::renew(&pool, &old, 3600).await?);
    assert!(!outbox::finish(&pool, &old, None, false).await?);
    assert!(outbox::finish(&pool, &current, None, false).await?);

    pool.close().await;
    let drop: String =
        sqlx::query_scalar("SELECT pg_catalog.format('DROP SCHEMA %I CASCADE',$1::text)")
            .bind(&schema)
            .fetch_one(&root)
            .await?;
    sqlx::query(AssertSqlSafe(drop)).execute(&root).await?;
    Ok(())
}
