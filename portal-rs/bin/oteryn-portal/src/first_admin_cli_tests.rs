use super::*;
use oteryn_identity::{mfa::Mfa, password};
use serde_json::{Value, json};
use sqlx::{
    AssertSqlSafe,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use std::time::Duration;
use totp_rs::{Algorithm, TOTP};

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
            let code = TOTP::new(Algorithm::SHA1, 6, 1, 30, secret.to_vec())?.generate_current()?;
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
        sqlx::query(AssertSqlSafe(format!(
            "DROP SCHEMA {} CASCADE",
            self.schema
        )))
        .execute(&self.admin)
        .await?;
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
        bootstrap(&db.pool, first, Mode::Administrator),
        bootstrap(&db.pool, second, Mode::Administrator),
        release
    );
    released??;
    let winner = match (a, b) {
        (Ok(()), Err(Error::AlreadyBootstrapped)) => first_id,
        (Err(Error::AlreadyBootstrapped), Ok(())) => second_id,
        outcomes => return Err(format!("expected one bootstrap success, got {outcomes:?}").into()),
    };
    assert!(matches!(
        bootstrap(&db.pool, first, Mode::Administrator).await,
        Err(Error::AlreadyBootstrapped)
    ));
    assert!(matches!(
        bootstrap(&db.pool, second, Mode::Administrator).await,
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
        bootstrap(&db.pool, first, Mode::Administrator).await,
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
        bootstrap(&db.pool, "unknown@example.invalid", Mode::Administrator).await,
        Err(Error::IneligibleAccount)
    ));
    assert!(matches!(
        bootstrap(&db.pool, email, Mode::Administrator).await,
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
        bootstrap(&db.pool, closing, Mode::Administrator).await,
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
        bootstrap(&db.pool, confirmed, Mode::Administrator).await,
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
        bootstrap(&db.pool, email, Mode::Administrator).await,
        Err(Error::Audit(_))
    ));
    assert_eq!(db.counts().await?, (0, 0));
    sqlx::query("ALTER TABLE audit_log DROP CONSTRAINT reject_first_admin")
        .execute(&db.pool)
        .await?;
    bootstrap(&db.pool, email, Mode::Administrator).await?;
    assert_eq!(db.counts().await?, (1, 1));
    db.close().await
}

#[test]
fn parses_only_the_scoped_approver_command() {
    assert_eq!(
        command_args(["--add-approver", "--email", " Approver@Example.INVALID "]),
        Some((Mode::Approver, "approver@example.invalid".into())),
    );
    assert_eq!(command_args(["--add-approver", "--email"]), None);
    assert_eq!(
        command_args([
            "--add-approver",
            "--email",
            "approver@example.invalid",
            "--role",
            "platform_admin"
        ]),
        None,
    );
}

#[tokio::test]
async fn postgres_first_approver_bootstrap_enables_independent_panel_approval() -> TestResult {
    use crate::staff_host::tests::{TestStaff, staff_case};
    use axum::http::StatusCode;
    use tower::ServiceExt;

    if !staff_case(
        "postgres_first_approver_bootstrap_enables_independent_panel_approval",
        &[("OTERYN_ADMIN_PRIVILEGED_GRANTS", "true")],
    )? {
        return Ok(());
    }
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let first_email = "first@example.invalid";
    let approver_email = "approver@example.invalid";
    let other_email = "other@example.invalid";
    let first = db.account(first_email, true).await?;
    let approver = db.account(approver_email, true).await?;
    let other = db.account(other_email, true).await?;
    let unconfirmed = "unconfirmed@example.invalid";
    db.account(unconfirmed, false).await?;

    assert!(matches!(
        bootstrap(&db.pool, approver_email, Mode::Approver).await,
        Err(Error::ApproverBootstrapClosed)
    ));
    bootstrap(&db.pool, first_email, Mode::Administrator).await?;
    assert!(matches!(
        bootstrap(&db.pool, first_email, Mode::Approver).await,
        Err(Error::ApproverBootstrapClosed)
    ));
    assert!(matches!(
        bootstrap(&db.pool, unconfirmed, Mode::Approver).await,
        Err(Error::IneligibleAccount)
    ));

    let first_session = TestStaff::session(&db.pool, first).await?;
    let old_approver_session = TestStaff::session(&db.pool, approver).await?;
    let app = oteryn_admin::web::configured_router(db.pool.clone())?;
    let role_id = |role| {
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM roles WHERE key=$1")
            .bind(role)
            .fetch_one(&db.pool)
    };
    let platform = role_id("platform_admin").await?;
    let security = role_id("security_admin").await?;
    let post = |staff: &TestStaff, data: String| {
        staff.post(
            "/admin/roles",
            "staff.example.test",
            format!("_csrf={}&{data}", staff.csrf),
        )
    };
    let propose = |target, role| format!("action=request-grant&account={target}&role={role}");
    let approve = |proposal| format!("action=approve-grant&grant_request={proposal}&version=1");
    let pending = |target, role| {
        sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM privileged_role_grants WHERE target=$1 AND role=$2 AND approved_by IS NULL",
    ).bind(target).bind(role).fetch_one(&db.pool)
    };

    for role in [platform, security] {
        assert_eq!(
            app.clone()
                .oneshot(post(
                    &first_session,
                    format!("action=grant&account={other}&role={role}")
                )?)
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
    }
    assert_eq!(
        app.clone()
            .oneshot(post(&first_session, propose(approver, security))?)
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );
    let older = pending(approver, security).await?;
    assert_eq!(
        app.clone()
            .oneshot(post(&first_session, approve(older))?)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );

    sqlx::query("ALTER TABLE audit_log ADD CONSTRAINT reject_approver_bootstrap CHECK (action <> 'rbac.first_admin.approver_bootstrapped')")
        .execute(&db.pool).await?;
    let (mode, email) =
        command_args(["--add-approver", "--email", approver_email]).ok_or("bad CLI args")?;
    assert!(matches!(
        bootstrap(&db.pool, &email, mode).await,
        Err(Error::Audit(_))
    ));
    assert_eq!(db.counts().await?, (1, 1));
    let live: bool = sqlx::query_scalar(
        "SELECT expires_at>clock_timestamp() FROM privileged_role_grants WHERE id=$1",
    )
    .bind(older)
    .fetch_one(&db.pool)
    .await?;
    assert!(live);
    sqlx::query("ALTER TABLE audit_log DROP CONSTRAINT reject_approver_bootstrap")
        .execute(&db.pool)
        .await?;
    let (a, b) = tokio::join!(
        bootstrap(&db.pool, &email, mode),
        bootstrap(&db.pool, &email, mode),
    );
    assert!(matches!(
        (a, b),
        (Ok(()), Err(Error::ApproverBootstrapClosed))
            | (Err(Error::ApproverBootstrapClosed), Ok(()))
    ));
    let (winner, candidate) = (approver, other);
    assert_eq!(db.counts().await?, (2, 2));
    let log: Value = sqlx::query_scalar(
        "SELECT after FROM audit_log WHERE actor IS NULL AND action=$1 AND target=$2",
    )
    .bind(APPROVER_ACTION)
    .bind(winner.to_string())
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(
        log,
        json!({"assigned": true, "role": security, "first_administrator": first})
    );
    assert!(matches!(
        bootstrap(&db.pool, &email, mode).await,
        Err(Error::ApproverBootstrapClosed)
    ));
    {
        let state: (bool, i64, i64) = sqlx::query_as(
            "SELECT expires_at<=clock_timestamp(),
                    (SELECT count(*) FROM web_sessions WHERE account_id=$2),
                    (SELECT count(*) FROM account_mfa_tokens WHERE account_id=$2)
             FROM privileged_role_grants WHERE id=$1",
        )
        .bind(older)
        .bind(winner)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(state, (true, 0, 0));
        assert_ne!(
            app.clone()
                .oneshot(old_approver_session.get("/admin/roles", "staff.example.test")?)
                .await?
                .status(),
            StatusCode::OK,
        );
    }
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1 AND role_id=$2")
        .bind(winner)
        .bind(security)
        .execute(&db.pool)
        .await?;
    assert!(matches!(
        bootstrap(&db.pool, other_email, mode).await,
        Err(Error::ApproverBootstrapClosed)
    ));
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
        .bind(winner)
        .bind(security)
        .execute(&db.pool)
        .await?;
    let approver_session = TestStaff::session(&db.pool, winner).await?;
    for role in [platform, security] {
        assert_eq!(
            app.clone()
                .oneshot(post(&first_session, propose(candidate, role))?)
                .await?
                .status(),
            StatusCode::SEE_OTHER
        );
        let proposal: Uuid = sqlx::query_scalar("SELECT id FROM privileged_role_grants WHERE target=$1 AND role=$2 AND approved_by IS NULL AND expires_at>clock_timestamp() ORDER BY id DESC LIMIT 1")
            .bind(candidate).bind(role).fetch_one(&db.pool).await?;
        assert_eq!(
            app.clone()
                .oneshot(post(&first_session, approve(proposal))?)
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            app.clone()
                .oneshot(post(&approver_session, approve(proposal))?)
                .await?
                .status(),
            StatusCode::SEE_OTHER
        );
        assert_eq!(
            app.clone()
                .oneshot(post(&approver_session, approve(proposal))?)
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        let durable: (Uuid, bool) = sqlx::query_as(
            "SELECT approved_by, EXISTS(SELECT FROM account_roles WHERE account_id=$2 AND role_id=$3)
             FROM privileged_role_grants WHERE id=$1",
        ).bind(proposal).bind(candidate).bind(role).fetch_one(&db.pool).await?;
        assert_eq!(durable, (winner, true));
    }
    db.close().await
}
