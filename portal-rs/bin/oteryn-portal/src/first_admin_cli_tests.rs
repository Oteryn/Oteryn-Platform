use super::*;
use oteryn_identity::{mfa::Mfa, password};
use serde_json::{Value, json};
use sqlx::{
    AssertSqlSafe,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use std::time::Duration;
use totp_rs::Builder;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

struct Database {
    pool: PgPool,
    admin: PgPool,
    schema: String,
}

impl Database {
    async fn new() -> TestResult<Option<Self>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIPPED first-admin PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(None);
        };
        let admin = PgPool::connect(&url).await?;
        let schema = format!("first_admin_{}", Uuid::now_v7().simple());
        sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let options = url
            .parse::<PgConnectOptions>()?
            .options([
                ("search_path", schema.as_str()),
                ("default_transaction_isolation", "repeatable read"),
            ])
            .application_name(&schema);
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await?;
        oteryn_db::migrate(&pool).await?;
        Ok(Some(Self {
            pool,
            admin,
            schema,
        }))
    }

    async fn account(&self, email: &str, confirmed: bool) -> TestResult<Uuid> {
        let password = Uuid::now_v7().to_string();
        let hash = password::hash(&password)?;
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts (email, password_hash, status, email_verified_at, locale)
             VALUES ($1, $2, 'active', now(), 'en') RETURNING id",
        )
        .bind(email)
        .bind(hash)
        .fetch_one(&self.pool)
        .await?;
        let mfa = Mfa::new(self.pool.clone(), [23; 32]);
        let secret = [27; 20];
        mfa.enroll_with_secret(id, &password, secret)
            .await?
            .ok_or("test account MFA enrollment failed")?;
        if confirmed {
            let code = Builder::new()
                .with_secret(secret)
                .build()?
                .generate_current()
                .to_string();
            mfa.confirm(id, &password, &code)
                .await?
                .ok_or("test account MFA confirmation failed")?;
        }
        Ok(id)
    }

    async fn counts(&self) -> TestResult<(i64, i64)> {
        Ok(sqlx::query_as(
            "SELECT (SELECT count(*) FROM account_roles),
                    (SELECT count(*) FROM audit_log WHERE actor IS NULL)",
        )
        .fetch_one(&self.pool)
        .await?)
    }

    async fn close(self) -> TestResult {
        self.pool.close().await;
        // The schema consists of a fixed prefix and generated UUID hex.
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema).await?;
        self.admin.close().await;
        Ok(())
    }
}

#[test]
fn parses_only_the_email_argument() {
    assert_eq!(
        email_arg(["--email", " Operator@Example.INVALID "]),
        Some("operator@example.invalid".to_owned())
    );
    assert_eq!(email_arg(["--email", "no-at-sign"]), None);
    assert_eq!(email_arg(["--email"]), None);
    assert_eq!(
        email_arg(["--email", "operator@example.invalid", "--role", "owner"]),
        None
    );
}

#[test]
fn initial_approval_requires_a_v7_request_and_explicit_target() -> TestResult {
    let request: Uuid = "01936f3a-1c2b-7d4e-8f5a-0b1c2d3e4f50".parse()?;
    let target = Uuid::now_v7();
    let request_arg = request.to_string();
    let target_arg = target.to_string();
    assert!(matches!(
        approval_args(&["--approve-grant", &request_arg, "--target", &target_arg]),
        Some(Command::Approve { request: parsed, target: recipient })
            if parsed == request && recipient == target
    ));
    assert!(approval_args(&["--approve-grant", &request_arg]).is_none());
    assert!(approval_args(&["--approve-grant", "bad-id", "--target", &target_arg]).is_none());
    let nil = Uuid::nil().to_string();
    assert!(approval_args(&["--approve-grant", &nil, "--target", &target_arg]).is_none());
    assert!(approval_args(&["--approve-grant", &request_arg, "--target", &nil]).is_none());
    Ok(())
}

#[test]
fn create_account_parses_localized_operator_input() {
    assert!(matches!(
        create_account_args(&["create-account", "--email", "Operator@Example.Test", "--locale", "pl"]),
        Some(Command::CreateAccount { email, locale: "pl" }) if email == "operator@example.test"
    ));
    assert!(
        create_account_args(&[
            "create-account",
            "--email",
            "operator@example.test",
            "--locale",
            "fr"
        ])
        .is_none()
    );
    assert!(
        create_account_args(&[
            "create-account",
            "--email",
            "Name <operator@example.test>",
            "--locale",
            "en"
        ])
        .is_none()
    );
}

#[test]
fn create_account_password_input_is_bounded_and_preserves_spaces() -> TestResult {
    assert_eq!(
        read_password("  test password  \r\n".as_bytes())?,
        "  test password  "
    );
    assert!(read_password("  test\npassword  ".as_bytes()).is_err());
    assert!(read_password("ć".repeat(128).as_bytes()).is_ok());
    assert!(read_password("ć".repeat(129).as_bytes()).is_err());
    assert!(read_password(&[0xff][..]).is_err());
    Ok(())
}

#[tokio::test]
async fn concurrent_bootstraps_commit_one_grant_and_system_audit() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let first = "first@example.invalid";
    let second = "second@example.invalid";
    let first_id = db.account(first, true).await?;
    let second_id = db.account(second, true).await?;

    // Hold the writer fence until both targets have reached it, so the race
    // tests the shared RBAC lock even though the account row locks differ.
    let mut fence = db.pool.begin().await?;
    rbac::lock_mutation(&mut fence).await?;
    let release = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity WHERE application_name=$1
                 AND wait_event_type='Lock' AND wait_event='advisory'",
            )
            .bind(&db.schema)
            .fetch_one(&db.admin)
            .await?;
            if waiting == 2 {
                return fence.commit().await;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    let (a, b, released) = tokio::join!(
        bootstrap(&db.pool, first),
        bootstrap(&db.pool, second),
        release
    );
    released??;
    let winner = match (a, b) {
        (Ok(()), Err(Error::AlreadyBootstrapped)) => first_id,
        (Err(Error::AlreadyBootstrapped), Ok(())) => second_id,
        outcomes => return Err(format!("expected one bootstrap success, got {outcomes:?}").into()),
    };
    assert!(matches!(
        bootstrap(&db.pool, first).await,
        Err(Error::AlreadyBootstrapped)
    ));
    assert!(matches!(
        bootstrap(&db.pool, second).await,
        Err(Error::AlreadyBootstrapped)
    ));
    assert_eq!(db.counts().await?, (1, 1));
    let role: Uuid = sqlx::query_scalar(
        "SELECT ar.role_id FROM account_roles ar JOIN roles r ON r.id=ar.role_id
         WHERE ar.account_id=$1 AND r.key='platform_admin' AND r.built_in",
    )
    .bind(winner)
    .fetch_one(&db.pool)
    .await?;
    let (actor, target, before, after, request_id): (Option<Uuid>, String, Value, Value, Uuid) =
        sqlx::query_as(
            "SELECT actor, target, before, after, request_id FROM audit_log
             WHERE action='rbac.first_admin.bootstrapped'",
        )
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(actor, None);
    assert_eq!(target, winner.to_string());
    assert_eq!(before, json!({"role": role, "assigned": false}));
    assert_eq!(after, json!({"role": role, "assigned": true}));
    assert!(!request_id.is_nil());

    // The immutable audit also closes bootstrap if an out-of-band deletion
    // leaves the instance without its first assignment.
    sqlx::query("DELETE FROM account_roles")
        .execute(&db.pool)
        .await?;
    assert!(matches!(
        bootstrap(&db.pool, first).await,
        Err(Error::AlreadyBootstrapped)
    ));
    assert_eq!(db.counts().await?, (0, 1));
    db.close().await
}

#[tokio::test]
async fn bootstrap_refuses_unconfirmed_accounts_and_existing_staff_assignments() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let email = "operator@example.invalid";
    let account = db.account(email, false).await?;
    assert!(matches!(
        bootstrap(&db.pool, "unknown@example.invalid").await,
        Err(Error::IneligibleAccount)
    ));
    assert!(matches!(
        bootstrap(&db.pool, email).await,
        Err(Error::IneligibleAccount)
    ));
    let closing = "closing@example.invalid";
    let closing_id = db.account(closing, true).await?;
    sqlx::query(
        "INSERT INTO account_terminations (account_id, scheduled_for)
         VALUES ($1, now() + interval '2 days')",
    )
    .bind(closing_id)
    .execute(&db.pool)
    .await?;
    assert!(matches!(
        bootstrap(&db.pool, closing).await,
        Err(Error::IneligibleAccount)
    ));
    assert_eq!(db.counts().await?, (0, 0));

    let confirmed = "confirmed@example.invalid";
    db.account(confirmed, true).await?;
    sqlx::query(
        "INSERT INTO account_roles (account_id, role_id)
         SELECT $1, id FROM roles WHERE key='support'",
    )
    .bind(account)
    .execute(&db.pool)
    .await?;
    assert!(matches!(
        bootstrap(&db.pool, confirmed).await,
        Err(Error::AlreadyBootstrapped)
    ));
    assert_eq!(db.counts().await?, (1, 0));
    db.close().await
}

#[tokio::test]
async fn audit_failure_rolls_back_the_grant() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let email = "operator@example.invalid";
    db.account(email, true).await?;
    sqlx::query(
        "ALTER TABLE audit_log ADD CONSTRAINT reject_first_admin
         CHECK (action <> 'rbac.first_admin.bootstrapped')",
    )
    .execute(&db.pool)
    .await?;
    assert!(matches!(
        bootstrap(&db.pool, email).await,
        Err(Error::Audit(_))
    ));
    assert_eq!(db.counts().await?, (0, 0));
    sqlx::query("ALTER TABLE audit_log DROP CONSTRAINT reject_first_admin")
        .execute(&db.pool)
        .await?;
    bootstrap(&db.pool, email).await?;
    assert_eq!(db.counts().await?, (1, 1));
    db.close().await
}

#[tokio::test]
async fn first_admin_session_revocation_waits_for_ingress() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let email = "bootstrap-authority@example.invalid";
    let account = db.account(email, true).await?;
    let session = oteryn_db::test_support::authority_session_fixture(&db.pool, account).await?;
    oteryn_db::test_support::contend_authority_writer(
        &db.pool,
        &session,
        bootstrap(&db.pool, email),
    )
    .await??;
    assert_eq!(db.counts().await?, (1, 1));
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT FROM web_sessions WHERE id_hash=$1)")
            .bind(session)
            .fetch_one(&db.pool)
            .await?;
    assert!(!exists);
    db.close().await
}
