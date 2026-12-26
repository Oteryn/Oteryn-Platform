use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use oteryn_identity::{login::Credentials, mfa::Mfa, password};
use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, PgPool};
use std::{
    net::{SocketAddr, TcpListener},
    process::{Child, Command, Output, Stdio},
    time::Duration,
};
use tokio::net::TcpStream;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
const PASSWORD: &str = "example-test-password-345";
const MFA_KEY: [u8; 32] = [23; 32];
const CSRF: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn portal(url: &str, grants: bool) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_oteryn-portal"));
    command
        .env_clear()
        .env("OTERYN_ENV", "production")
        .env("OTERYN_DATABASE_URL", url)
        .env("OTERYN_ADMIN_PANEL", "true")
        .env("OTERYN_ADMIN_HOST", "staff.test")
        .env("OTERYN_ADMIN_PRIVILEGED_GRANTS", grants.to_string())
        .env("OTERYN_ADMIN_CONSOLE", "true")
        .env("OTERYN_ACCOUNT_EXPORT_ENABLED", "true")
        .env("OTERYN_ACCOUNT_CREDENTIALS", "true")
        .env("OTERYN_PUBLIC_ORIGIN", "https://portal.test")
        .env("OTERYN_MFA_KEY", "17".repeat(32));
    command
}

struct Server {
    child: Child,
    address: SocketAddr,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    async fn start(url: &str, grants: bool) -> TestResult<Self> {
        let address = TcpListener::bind("127.0.0.1:0")?.local_addr()?;
        let mut server = Self {
            child: portal(url, grants)
                .env("OTERYN_BIND", address.to_string())
                .env(
                    "OTERYN_NOTIFY_UNSUBSCRIBE_KEY",
                    "synthetic-bootstrap-test-key-00000000",
                )
                .env(
                    "OTERYN_NOTIFY_UNSUBSCRIBE_URL",
                    "https://portal.test/unsubscribe",
                )
                .arg("serve")
                .spawn()?,
            address,
        };
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                if TcpStream::connect(address).await.is_ok() {
                    return Ok::<_, std::io::Error>(());
                }
                if let Some(status) = server.child.try_wait()? {
                    return Err(std::io::Error::other(format!("serve exited with {status}")));
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await??;
        Ok(server)
    }

    async fn request(
        &self,
        path: &str,
        session: &str,
        form: Option<&str>,
    ) -> TestResult<(StatusCode, String)> {
        let host = if path.contains("/account/privacy/export") {
            "portal.test"
        } else {
            "staff.test"
        };
        let request = if let Some(form) = form {
            Request::post(path)
                .header("origin", format!("https://{host}"))
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(form.to_owned()))
        } else {
            Request::get(path).body(Body::empty())
        }?;
        let (mut parts, body) = request.into_parts();
        parts.headers.insert("host", host.parse()?);
        parts.headers.insert(
            "cookie",
            format!("{}={session}", oteryn_web::session::COOKIE_NAME).parse()?,
        );
        let stream = TcpStream::connect(self.address).await?;
        let (mut sender, connection) = http1::handshake(TokioIo::new(stream)).await?;
        tokio::spawn(connection);
        let response = sender
            .send_request(Request::from_parts(parts, body))
            .await?;
        let status = response.status();
        let bytes = axum::body::to_bytes(Body::new(response.into_body()), 500_000).await?;
        Ok((status, String::from_utf8(bytes.to_vec())?))
    }

    async fn role_change(&self, session: &str, form: &str, expected: StatusCode) -> TestResult {
        let (status, body) = self.request("/admin/roles", session, Some(form)).await?;
        assert_eq!(status, expected, "role form {form}: {body}");
        Ok(())
    }
}

struct Account {
    id: Uuid,
    email: String,
    recovery: Vec<String>,
}

impl Account {
    async fn create(pool: &PgPool, name: &str) -> TestResult<Self> {
        let email = format!("{name}@example.invalid");
        let id = sqlx::query_scalar(
            "INSERT INTO accounts (email,password_hash,status,email_verified_at,locale)
             VALUES ($1,$2,'active',now(),'en') RETURNING id",
        )
        .bind(&email)
        .bind(password::hash(PASSWORD)?)
        .fetch_one(pool)
        .await?;
        let mfa = Mfa::new(pool.clone(), MFA_KEY);
        mfa.enroll_with_secret(id, PASSWORD, [27; 20])
            .await?
            .ok_or("test account MFA enrollment failed")?;
        // These accounts predate the current schema, and `Mfa::confirm` writes
        // columns added after it. Record the confirmation and recovery codes
        // as the confirmation of that schema stored them.
        sqlx::query(
            "UPDATE account_mfa_totp SET confirmed=true,updated_at=now() WHERE account_id=$1",
        )
        .bind(id)
        .execute(pool)
        .await?;
        sqlx::query("UPDATE accounts SET login_mfa_required=true,updated_at=now() WHERE id=$1")
            .bind(id)
            .execute(pool)
            .await?;
        let mut recovery = Vec::new();
        for _ in 0..8 {
            let code = oteryn_identity::mfa::random_token()?;
            sqlx::query("INSERT INTO account_recovery_codes(account_id,code_hash) VALUES($1,$2)")
                .bind(id)
                .bind(oteryn_identity::mfa::digest(&code))
                .execute(pool)
                .await?;
            recovery.push(code);
        }
        Ok(Self {
            id,
            email,
            recovery,
        })
    }

    async fn session(&mut self, pool: &PgPool) -> TestResult<String> {
        // Use real MFA grants while provisioning the browser cookie fixture.
        let mfa = Mfa::new(pool.clone(), MFA_KEY);
        let challenge = mfa
            .begin_login(&Credentials {
                email: self.email.clone(),
                password: PASSWORD.into(),
            })
            .await?
            .ok_or("test MFA challenge failed")?;
        let code = self.recovery.pop().ok_or("no test recovery code")?;
        let auth = mfa
            .complete(&challenge.token, &code, false)
            .await?
            .ok_or("test MFA login failed")?;
        let session = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
        let session_hash: [u8; 32] = Sha256::digest(session.as_bytes()).into();
        sqlx::query(
            "INSERT INTO web_sessions (id_hash,account_id,authorization_generation,csrf_token,data,
                 user_agent_summary,idle_expires_at,absolute_expires_at,sudo_until)
             SELECT $1,id,native_security_generation,$2,jsonb_build_object('mfa_grant',$3::text),
                 'first-admin test',now()+interval '1 hour',now()+interval '1 hour',now()+interval '5 minutes'
             FROM accounts WHERE id=$4",
        )
        .bind(session_hash.as_slice())
        .bind(CSRF)
        .bind(auth.grant)
        .bind(self.id)
        .execute(pool)
        .await?;
        Ok(session)
    }
}

fn outcome(output: Output, code: i32, message: &str) {
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    let stream = if code == 0 {
        output.stdout
    } else {
        output.stderr
    };
    assert!(
        String::from_utf8_lossy(&stream).contains(message),
        "{stream:?}"
    );
}

#[tokio::test]
async fn production_bootstrap_establishes_second_role_manager() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let root = oteryn_db::lazy_pool(&url)?;
    let schema = format!("first_pair_{}", Uuid::now_v7().simple());
    let separator = if url.contains('?') { '&' } else { '?' };
    let url = format!("{url}{separator}options=-csearch_path%3D{schema}");
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let pool = oteryn_db::lazy_pool(&url)?;
    let result = exercise(&url, &pool).await;
    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&root)
        .await?;
    result
}

async fn exercise(url: &str, pool: &PgPool) -> TestResult {
    // Start from the production-shaped schema and bootstrap evidence that
    // already existed before operator approvals were introduced.
    oteryn_db::MIGRATOR.run_to(20261206103040, pool).await?;
    let mut first = Account::create(pool, "first").await?;
    let mut second = Account::create(pool, "second").await?;
    let third = Account::create(pool, "third").await?;
    outcome(
        portal(url, false)
            .args(["first-admin", "--email", &first.email])
            .output()?,
        0,
        "First administrator granted",
    );
    let old_request: Uuid = sqlx::query_scalar(
        "INSERT INTO privileged_role_grants (id, target, requester, role, role_key, permissions)
         SELECT uuidv7(),$1,$2,r.id,r.key,
             ARRAY(SELECT permission FROM role_permissions WHERE role_id=r.id ORDER BY permission)
         FROM roles r WHERE r.key='platform_admin' RETURNING id",
    )
    .bind(third.id)
    .bind(first.id)
    .fetch_one(pool)
    .await?;
    oteryn_db::migrate(pool).await?;

    let first_session = first.session(pool).await?;
    let old_second_session = second.session(pool).await?;
    let role: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE key='security_admin'")
        .fetch_one(pool)
        .await?;
    let request = format!(
        "action=request-grant&account={}&role={role}&reason=role_assignment",
        second.id
    );
    let submit = format!("_csrf={CSRF}&{request}");
    let approval = |id: Uuid| {
        format!(
            "_csrf={CSRF}&action=approve-grant&grant_request={id}&version=1&reason=role_assignment"
        )
    };
    let operator = |grants, id: Uuid, target: Uuid| {
        let mut command = portal(url, grants);
        command.args([
            "first-admin",
            "--approve-grant",
            &id.to_string(),
            "--target",
            &target.to_string(),
        ]);
        command
    };
    let off = Server::start(url, false).await?;
    for lang in ["en", "pl"] {
        let (status, body) = off
            .request(&format!("/admin/roles?lang={lang}"), &first_session, None)
            .await?;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("value=\"grant\""));
        assert!(!body.contains("value=\"request-grant\""));
        assert!(!body.contains(&old_request.to_string()));
    }
    off.role_change(&first_session, &submit, StatusCode::NOT_FOUND)
        .await?;
    off.role_change(
        &first_session,
        &approval(old_request),
        StatusCode::NOT_FOUND,
    )
    .await?;
    drop(off);

    let on = Server::start(url, true).await?;
    on.role_change(&first_session, &request, StatusCode::FORBIDDEN)
        .await?;
    on.role_change(&first_session, &submit, StatusCode::SEE_OTHER)
        .await?;
    let id: Uuid = sqlx::query_scalar("SELECT id FROM privileged_role_grants WHERE target=$1")
        .bind(second.id)
        .fetch_one(pool)
        .await?;
    on.role_change(&first_session, &approval(id), StatusCode::FORBIDDEN)
        .await?;
    let (status, body) = on
        .request("/admin/roles?lang=en", &first_session, None)
        .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("value=\"request-grant\""));

    let second_id = second.id;
    let granted = || async {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT FROM account_roles WHERE account_id=$1 AND role_id=$2)",
        )
        .bind(second_id)
        .bind(role)
        .fetch_one(pool)
        .await
    };
    assert!(!granted().await?);
    // The normal operator grant remains restricted. Console approval has its own
    // flag, requires the expected target and only supports the built-in security role.
    outcome(
        portal(url, true)
            .args([
                "admin-cli",
                "staff",
                "grant-role",
                "--email",
                &second.email,
                "--role",
                "security_admin",
            ])
            .output()?,
        2,
        "access denied",
    );
    outcome(
        operator(true, Uuid::nil(), second.id).output()?,
        2,
        "Usage:",
    );
    outcome(
        operator(true, id, third.id).output()?,
        2,
        "approval refused",
    );
    outcome(
        operator(true, old_request, third.id).output()?,
        2,
        "approval refused",
    );
    outcome(
        operator(false, id, second.id).output()?,
        2,
        "requires OTERYN_ADMIN_PRIVILEGED_GRANTS=true",
    );
    sqlx::query("UPDATE account_mfa_totp SET confirmed=false WHERE account_id=$1")
        .bind(second.id)
        .execute(pool)
        .await?;
    outcome(
        operator(true, id, second.id).output()?,
        2,
        "approval refused",
    );
    sqlx::query("UPDATE account_mfa_totp SET confirmed=true WHERE account_id=$1")
        .bind(second.id)
        .execute(pool)
        .await?;

    sqlx::query("ALTER TABLE audit_log ADD CONSTRAINT refuse_operator_audit CHECK (actor_source IS DISTINCT FROM 'operator-cli') NOT VALID")
        .execute(pool).await?;
    outcome(
        operator(true, id, second.id).output()?,
        1,
        "Could not complete role-manager approval",
    );
    assert!(!granted().await?);
    sqlx::query("ALTER TABLE audit_log DROP CONSTRAINT refuse_operator_audit")
        .execute(pool)
        .await?;
    for lang in ["en", "pl"] {
        let (status, body) = on
            .request(&format!("/admin/roles?lang={lang}"), &first_session, None)
            .await?;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains(&id.to_string()));
        assert!(!body.contains("value=\"approve-grant\""));
    }

    // Retry in fresh processes. The shared fence permits exactly one commit.
    let retry_a = operator(true, id, second.id)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let retry_b = operator(true, id, second.id).output()?;
    let retry_a = retry_a.wait_with_output()?;
    if retry_a.status.success() {
        outcome(retry_a, 0, "Second role manager granted");
        outcome(retry_b, 2, "approval refused");
    } else {
        outcome(retry_b, 0, "Second role manager granted");
        outcome(retry_a, 2, "approval refused");
    }
    assert!(granted().await?);
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE actor IS NULL AND actor_source='operator-cli'
         AND request_id=$1 AND action='rbac.role.granted' AND target=$2 AND after->>'requested_by'=$3",
    )
    .bind(id)
    .bind(second.id.to_string())
    .bind(first.id.to_string())
    .fetch_one(pool)
    .await?;
    assert_eq!(count, 1);

    drop(on);
    let restarted = Server::start(url, true).await?;
    assert_eq!(
        restarted
            .request("/admin/roles", &old_second_session, None)
            .await?
            .0,
        StatusCode::SEE_OTHER
    );
    let fresh_session = second.session(pool).await?;
    for (lang, label) in [("en", "Request ID"), ("pl", "Identyfikator wniosku")] {
        let (status, body) = restarted
            .request(&format!("/admin/roles?lang={lang}"), &fresh_session, None)
            .await?;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains(label));
        assert!(body.contains(&format!("/admin/console/audit?lang={lang}")));
        assert!(body.contains(&old_request.to_string()));
        assert!(!body.contains(&id.to_string()));
        let (status, older) = restarted
            .request(
                &format!("/admin/roles?lang={lang}&grant_after={id}"),
                &fresh_session,
                None,
            )
            .await?;
        assert_eq!(status, StatusCode::OK);
        assert!(older.contains(&old_request.to_string()));
        let (status, audit) = restarted
            .request(
                &format!("/admin/console/audit?lang={lang}&request_id={id}"),
                &fresh_session,
                None,
            )
            .await?;
        assert_eq!(status, StatusCode::OK);
        assert!(audit.contains("operator-cli"));
        assert!(audit.contains("rbac.role.granted"));
        let (status, export) = restarted
            .request(
                &format!("/{lang}/account/privacy/export"),
                &fresh_session,
                Some(&format!("_csrf={CSRF}")),
            )
            .await?;
        assert_eq!(status, StatusCode::OK);
        let document: serde_json::Value = serde_json::from_str(&export)?;
        assert_eq!(document["account"]["id"], second.id.to_string());
        assert_eq!(document["account_roles"][0]["role_id"], role.to_string());
        assert_eq!(document["privileged_role_grants"][0]["id"], id.to_string());
    }
    restarted
        .role_change(&fresh_session, &approval(id), StatusCode::FORBIDDEN)
        .await?;
    // The second manager cannot approve a role broader than its own.
    restarted
        .role_change(
            &fresh_session,
            &approval(old_request),
            StatusCode::FORBIDDEN,
        )
        .await?;
    outcome(
        operator(true, id, second.id).output()?,
        2,
        "approval refused",
    );
    // Console approval is single-use: once used, it stays closed even when the
    // second manager no longer holds the role.
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(second.id)
        .execute(pool)
        .await?;
    let third_request = format!(
        "_csrf={CSRF}&action=request-grant&account={}&role={role}&reason=role_assignment",
        third.id
    );
    restarted
        .role_change(&first_session, &third_request, StatusCode::SEE_OTHER)
        .await?;
    let later_request: Uuid =
        sqlx::query_scalar("SELECT id FROM privileged_role_grants WHERE target=$1 AND role=$2")
            .bind(third.id)
            .bind(role)
            .fetch_one(pool)
            .await?;
    outcome(
        operator(true, later_request, third.id).output()?,
        2,
        "approval refused",
    );
    let third_granted: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT FROM account_roles WHERE account_id=$1)")
            .bind(third.id)
            .fetch_one(pool)
            .await?;
    assert!(!third_granted);
    assert!(!granted().await?);
    Ok(())
}

#[test]
fn grant_role_binary_requires_distinct_flags() -> TestResult {
    let result = Command::new(env!("CARGO_BIN_EXE_oteryn-portal"))
        .env_clear()
        .args([
            "admin-cli",
            "staff",
            "grant-role",
            "--role",
            "support",
            "--role",
            "support",
        ])
        .output()?;
    outcome(result, 2, "Usage:");
    Ok(())
}

#[tokio::test]
async fn postgres_grant_role_binary_records_one_assignment() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let root = oteryn_db::lazy_pool(&url)?;
    let schema = format!("staff_grant_{}", Uuid::now_v7().simple());
    let separator = if url.contains('?') { '&' } else { '?' };
    let url = format!("{url}{separator}options=-csearch_path%3D{schema}");
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let pool = oteryn_db::lazy_pool(&url)?;
    oteryn_db::migrate(&pool).await?;
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
        VALUES ('staff@example.invalid','fixture','active',now(),'en') RETURNING id",
    )
    .fetch_one(&pool)
    .await?;
    let session = || {
        sqlx::query("INSERT INTO web_sessions(id_hash,account_id,authorization_generation,csrf_token,data,user_agent_summary,idle_expires_at,absolute_expires_at)
        SELECT sha256(uuid_send(uuidv7())),id,native_security_generation,$2,'{}','staff test',now()+interval '1 hour',now()+interval '1 day' FROM accounts WHERE id=$1").bind(id).bind(CSRF).execute(&pool)
    };
    let effects = || {
        sqlx::query_as::<_,(i64,i64,i64)>("SELECT
        (SELECT count(*) FROM web_sessions WHERE account_id=$1),
        (SELECT count(*) FROM account_roles ar JOIN roles r ON r.id=ar.role_id WHERE ar.account_id=$1 AND r.key='support'),
        (SELECT count(*) FROM audit_log WHERE target=$1::uuid::text AND action='rbac.role.granted' AND actor IS NULL AND actor_source='operator-cli')").bind(id).fetch_one(&pool)
    };
    let grant = |email: &str, role: &str| {
        let mut cmd = portal(&url, false);
        cmd.args([
            "admin-cli",
            "staff",
            "grant-role",
            "--role",
            role,
            "--email",
            email,
        ]);
        cmd
    };
    let email = "staff@example.invalid";
    session().await?;
    for (target, role) in [
        ("missing@example.invalid", "support"),
        (email, "security_admin"),
        (email, "unknown_role"),
        ("invalid", "support"),
    ] {
        assert_eq!(grant(target, role).output()?.status.code(), Some(2));
        assert_eq!(effects().await?, (1, 0, 0));
    }
    let first = grant(email, "support").stdout(Stdio::piped()).spawn()?;
    let second = grant(email, "support").output()?;
    let mut results = [first.wait_with_output()?, second];
    results.sort_by_key(|result| result.stdout.clone());
    let [replay, created] = results;
    outcome(created, 0, "Role granted");
    outcome(replay, 0, "Role already assigned");
    assert_eq!(effects().await?, (0, 1, 1));
    session().await?;
    outcome(
        grant(email, "support").output()?,
        0,
        "Role already assigned",
    );
    assert_eq!(effects().await?, (1, 1, 1));
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema).await?;
    Ok(())
}
