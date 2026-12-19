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
