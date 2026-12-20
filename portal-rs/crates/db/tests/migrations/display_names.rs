use super::*;
use sqlx::{migrate::Migrate, types::Uuid};
use tokio::time::{Duration, timeout};

#[derive(Clone, Copy)]
enum Editor {
    Owner,
    Staff,
}

async fn edit(
    connection: &mut PgConnection,
    account: Uuid,
    editor: Editor,
    legacy: bool,
    name: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(account)
        .fetch_one(&mut *connection)
        .await?;
    let update = match (editor, legacy) {
        (Editor::Owner, true) => "UPDATE accounts SET profile_display_name=$2 WHERE id=$1",
        _ => "UPDATE accounts SET display_name=$2 WHERE id=$1",
    };
    sqlx::query(update)
        .bind(account)
        .bind(name)
        .execute(&mut *connection)
        .await?;

    match editor {
        Editor::Owner => {
            sqlx::query(
                "INSERT INTO audit_log(actor,action,target,before,after,request_id)
                 VALUES($1,'account.profile.updated',$1::text,'{}',
                        jsonb_build_object('has_display_name',$2::boolean),uuidv7())",
            )
            .bind(account)
            .bind(!name.is_empty())
            .execute(connection)
            .await?;
        }
        Editor::Staff => {
            sqlx::query(
                "INSERT INTO audit_log(actor,action,target,before,after,request_id)
                 VALUES(uuidv7(),'players.account.edited',$1,'{}',
                        '{\"field\":\"display-name\"}',uuidv7())",
            )
            .bind(account.to_string())
            .execute(connection)
            .await?;
        }
    }
    Ok(())
}

async fn first_transaction_commits_last(
    pool: &PgPool,
    account: Uuid,
    legacy: bool,
    first: (Editor, &str),
    second: (Editor, &str),
) -> TestResult {
    let mut commits_last = pool.begin().await?;
    let mut commits_first = pool.begin().await?;
    edit(&mut commits_first, account, second.0, legacy, second.1).await?;
    let waiting_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *commits_last)
        .await?;
    let (write, release) = timeout(Duration::from_secs(5), async {
        tokio::join!(
            edit(&mut commits_last, account, first.0, legacy, first.1),
            async {
                while !sqlx::query_scalar::<_, bool>(
                    "SELECT pg_backend_pid() = ANY(pg_blocking_pids($1))",
                )
                .bind(waiting_pid)
                .fetch_one(&mut *commits_first)
                .await?
                {}
                commits_first.commit().await
            }
        )
    })
    .await?;
    release?;
    write?;
    commits_last.commit().await?;
    Ok(())
}

async fn account(pool: &PgPool, email: &str) -> TestResult<Uuid> {
    Ok(sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,profile_display_name)
         VALUES($1,'fixture','active','en','Initial owner name') RETURNING id",
    )
    .bind(email)
    .fetch_one(pool)
    .await?)
}

#[tokio::test]
async fn display_name_cutover_gates_reversed_transaction_starts() -> TestResult {
    let (root, pool, database) = create_migration_database().await?;
    MIGRATOR.run_to(20261202102800, &pool).await?;
    let owner_last = account(&pool, "owner-last@example.test").await?;
    let staff_last = account(&pool, "staff-last@example.test").await?;
    let closed = account(&pool, "close-during-cutover@example.test").await?;
    let staff_name = "ą".repeat(80);

    for (id, last, first) in [
        (
            owner_last,
            (Editor::Owner, ""),
            (Editor::Staff, "Earlier staff name"),
        ),
        (
            staff_last,
            (Editor::Staff, staff_name.as_str()),
            (Editor::Owner, "Earlier owner name"),
        ),
        (
            closed,
            (Editor::Staff, "Staff name"),
            (Editor::Owner, "Owner name"),
        ),
    ] {
        first_transaction_commits_last(&pool, id, true, last, first).await?;
    }

    let Err(error) = migrate(&pool).await else {
        let name: String = sqlx::query_scalar("SELECT display_name FROM accounts WHERE id=$1")
            .bind(owner_last)
            .fetch_one(&pool)
            .await?;
        return Err(format!(
            "consolidated ambiguous edits and replaced the owner clear with {name:?}"
        )
        .into());
    };
    assert!(error.to_string().contains("display-name reconciliation"));
    // Calling the original SQL directly while the gate is up must also fail.
    let canonical = MIGRATOR
        .iter()
        .find(|entry| entry.version == 20261202102900)
        .ok_or("canonical migration missing")?;
    let mut direct = pool.acquire().await?;
    let Err(direct_error) = direct.apply(MIGRATOR.table_name(), canonical).await else {
        return Err("the freeze must reject the original migration".into());
    };
    assert!(
        direct_error
            .to_string()
            .contains("reconciliation is in progress")
    );
    drop(direct);
    let migrated: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version=20261202102900)",
    )
    .fetch_one(&pool)
    .await?;
    assert!(!migrated);
    for (id, account_name, profile_name) in [
        (owner_last, "Earlier staff name", ""),
        (staff_last, staff_name.as_str(), "Earlier owner name"),
    ] {
        let evidence: (String, String, Option<String>) = sqlx::query_as(
            "SELECT account_name,profile_name,choice FROM account_display_name_reconciliation
             WHERE account_id=$1",
        )
        .bind(id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(evidence, (account_name.into(), profile_name.into(), None));
    }

    // Neither legacy writer can change a name or add a successful edit audit
    // after the snapshot. The closure path can still erase both copies.
    for editor in [Editor::Owner, Editor::Staff] {
        let mut refused = pool.begin().await?;
        let Err(error) = edit(&mut refused, staff_last, editor, true, "Refused name").await else {
            return Err("legacy name edits must be frozen".into());
        };
        assert_eq!(
            error
                .as_database_error()
                .and_then(sqlx::error::DatabaseError::code)
                .as_deref(),
            Some("55000")
        );
        refused.rollback().await?;
    }
    let state: (String, String, i64) = sqlx::query_as(
        "SELECT display_name,profile_display_name,
                (SELECT count(*) FROM audit_log WHERE target=$1::text)
         FROM accounts WHERE id=$1",
    )
    .bind(staff_last)
    .fetch_one(&pool)
    .await?;
    assert_eq!(state, (staff_name.clone(), "Earlier owner name".into(), 2));

    sqlx::query(
        "UPDATE accounts SET status='closed',display_name='',profile_display_name='' WHERE id=$1",
    )
    .bind(closed)
    .execute(&pool)
    .await?;
    let retained: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM account_display_name_reconciliation WHERE account_id=$1)",
    )
    .bind(closed)
    .fetch_one(&pool)
    .await?;
    assert!(!retained);
    sqlx::query(
        "UPDATE account_display_name_reconciliation SET choice=CASE WHEN account_id=$1 THEN 'profile' ELSE 'account' END",
    )
    .bind(owner_last)
    .execute(&pool)
    .await?;

    migrate(&pool).await?;
    for (id, expected) in [
        (owner_last, ""),
        (staff_last, staff_name.as_str()),
        (closed, ""),
    ] {
        let state: (String, String, i64) = sqlx::query_as(
            "SELECT display_name,profile_display_name,display_name_revision FROM accounts WHERE id=$1",
        )
        .bind(id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(state, (expected.into(), expected.into(), 0));
    }

    // Start order is still inverted for new edits. The revisions follow
    // writes under the account lock, including an owner's explicit clear.
    first_transaction_commits_last(
        &pool,
        staff_last,
        false,
        (Editor::Owner, ""),
        (Editor::Staff, "After cutover"),
    )
    .await?;
    let mut refused = pool.begin().await?;
    edit(
        &mut refused,
        staff_last,
        Editor::Staff,
        false,
        "Rolled-back name",
    )
    .await?;
    // A staff edit can still be refused by the final authorization recheck.
    refused.rollback().await?;
    migrate(&pool).await?;
    let state: (String, i64) =
        sqlx::query_as("SELECT display_name,display_name_revision FROM accounts WHERE id=$1")
            .bind(staff_last)
            .fetch_one(&pool)
            .await?;
    assert_eq!(state, (String::new(), 2));
    let audit: Vec<(String, String)> = sqlx::query_as(
        "SELECT action,after->>'display_name_revision' FROM audit_log
         WHERE target=$1 AND after ? 'display_name_revision' ORDER BY created_at",
    )
    .bind(staff_last.to_string())
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        audit,
        [
            ("account.profile.updated".into(), "2".into()),
            ("players.account.edited".into(), "1".into()),
        ],
    );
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
        // divergent input and be able to apply both migrations.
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
            "SELECT EXISTS (SELECT 1 FROM _sqlx_migrations WHERE version IN (20261207100160, 20261220120430))",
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
