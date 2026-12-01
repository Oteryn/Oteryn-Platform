#[path = "email_change_test_db.rs"]
mod database;
use super::*;
use axum::{
    body::{Body, to_bytes},
    http::{Request as HttpRequest, header},
};
use tower::ServiceExt;
type TestResult = Result<(), Box<dyn std::error::Error>>;
fn req(
    method: &str,
    path: &str,
    cookie: &str,
    body: &str,
) -> Result<HttpRequest<Body>, Box<dyn std::error::Error>> {
    let mut request = HttpRequest::builder()
        .method(method)
        .uri(path)
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body.to_owned()))?;
    request
        .extensions_mut()
        .insert(ConnectInfo("192.0.2.44:1234".parse::<SocketAddr>()?));
    Ok(request)
}
fn test_router(service: Service, sessions: SessionLayer, mail_ready: bool) -> Router {
    router(service, sessions, mail_ready).layer(Extension(BrowserLogin(true)))
}

#[tokio::test]
async fn disabled_routes_are_absent() -> TestResult {
    let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
    let service = Service {
        pool: pool.clone(),
        enabled: false,
        origin: "https://portal.example.invalid".into(),
        security: Arc::new(DenySecurity),
    };
    let app = test_router(service, SessionLayer::new(pool), false);
    for path in ["/en/account/security/email", "/en/email-change/recover"] {
        assert_eq!(
            app.clone()
                .oneshot(req("GET", path, "", "")?)
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
    }
    Ok(())
}
#[tokio::test]
async fn postgres_browser_token_form_csrf_refusal_and_bad_input() -> TestResult {
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let service = Service {
        pool: db.pool.clone(),
        enabled: true,
        origin: "https://portal.example.invalid".into(),
        security: Arc::new(DenySecurity),
    };
    let app = test_router(service, SessionLayer::new(db.pool.clone()), false);
    let path = format!("/en/email-change/revert/{}", "a".repeat(64));
    let response = app.clone().oneshot(req("GET", &path, "", "")?).await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let cookie = response
        .headers()
        .get(header::SET_COOKIE)
        .ok_or("missing cookie")?
        .to_str()?
        .split(';')
        .next()
        .ok_or("empty cookie")?
        .to_owned();
    let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
    assert!(html.contains("This was not me"));
    assert!(html.contains("viewport"));
    assert!(html.contains("op-button"));
    let csrf = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .and_then(|v| v.split('"').next())
        .ok_or("missing CSRF")?;
    assert_eq!(
        app.clone()
            .oneshot(req("POST", &path, &cookie, "")?)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        app.clone()
            .oneshot(req("POST", &path, &cookie, &format!("_csrf={csrf}"))?)
            .await?
            .status(),
        StatusCode::FOUND
    );
    assert_eq!(
        app.clone()
            .oneshot(req(
                "POST",
                "/en/email-change/revert/bad",
                &cookie,
                &format!("_csrf={csrf}")
            )?)
            .await?
            .status(),
        StatusCode::FOUND
    );
    assert_eq!(
        app.oneshot(req("GET", "/en/account/security/email", "", "")?)
            .await?
            .status(),
        StatusCode::FOUND
    );
    db.close().await?;
    Ok(())
}
struct Authority;
type SecurityFuture<'a, T = bool> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, sqlx::Error>> + Send + 'a>>;
impl Security for Authority {
    fn prepare_recovery<'a>(
        &'a self,
        _: &'a PgPool,
        _: Option<Uuid>,
        raw: &'a str,
        _: bool,
    ) -> SecurityFuture<'a, Option<String>> {
        Box::pin(async move { Ok(Some(raw.to_owned())) })
    }

    fn proof<'a>(
        &'a self,
        _: &'a mut sqlx::PgConnection,
        _: Uuid,
        _: bool,
        proof: &'a str,
        _: bool,
    ) -> SecurityFuture<'a, Option<VerifiedProof>> {
        Box::pin(
            async move { Ok((proof == "verified-test-proof").then_some(VerifiedProof::Current)) },
        )
    }
    fn revoke<'a>(&'a self, _: &'a mut sqlx::PgConnection, _: Uuid) -> SecurityFuture<'a> {
        Box::pin(async { Ok(true) })
    }
}
#[tokio::test]
async fn postgres_browser_confirmation_changes_address_and_rejects_replay() -> TestResult {
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let id = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,'old@example.invalid',$2,'active','en',now())").bind(id).bind(oteryn_identity::password::hash("test-password")?).execute(&db.pool).await?;
    let service = Service {
        pool: db.pool.clone(),
        enabled: true,
        origin: "https://portal.example.invalid".into(),
        security: Arc::new(Authority),
    };
    assert_eq!(
        service
            .request(
                id,
                Request {
                    email: "new@example.invalid".into(),
                    email_confirmation: "new@example.invalid".into(),
                    current_password: "test-password".into(),
                    proof: "verified-test-proof".into(),
                    recovery: true,
                    backup: false
                }
            )
            .await?,
        Outcome::Requested
    );
    let mail: String = sqlx::query_scalar(
        "SELECT body FROM account_email_change_mail WHERE recipient='new@example.invalid'",
    )
    .fetch_one(&db.pool)
    .await?;
    let token = mail
        .rsplit('/')
        .next()
        .ok_or("missing confirmation token")?;
    let path = format!("/en/email-change/confirm/{token}");
    let app = test_router(service, SessionLayer::new(db.pool.clone()), false);
    let response = app.clone().oneshot(req("GET", &path, "", "")?).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response
        .headers()
        .get(header::SET_COOKIE)
        .ok_or("missing cookie")?
        .to_str()?
        .split(';')
        .next()
        .ok_or("empty cookie")?
        .to_owned();
    let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
    let csrf = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .and_then(|v| v.split('"').next())
        .ok_or("missing CSRF")?;
    let response = app
        .clone()
        .oneshot(req("POST", &path, &cookie, &format!("_csrf={csrf}"))?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(response.headers()[header::LOCATION], "/en/login");
    let email: String = sqlx::query_scalar("SELECT email FROM accounts WHERE id=$1")
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(email, "new@example.invalid");
    let response = app
        .oneshot(req("POST", &path, &cookie, &format!("_csrf={csrf}"))?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(response.headers()[header::LOCATION], path);
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn postgres_signed_out_email_recovery_uses_key_and_confirms_without_wait() -> TestResult {
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let account = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,'old@example.invalid',$2,'active','en',now())").bind(account).bind(oteryn_identity::password::hash("test-password")?).execute(&db.pool).await?;
    let mut keys = oteryn_identity::recovery_key::RecoveryKeys::new(db.pool.clone());
    keys.enabled = oteryn_identity::recovery_key::Enabled(true);
    let key = keys.generate(account, "test-password").await?;
    keys.confirm(account, "test-password", &key).await?;
    let service = Service {
        pool: db.pool.clone(),
        enabled: true,
        origin: "https://portal.example.invalid".into(),
        security: Arc::new(TransactionalSecurity(oteryn_identity::mfa::Mfa::new(
            db.pool.clone(),
            [9; 32],
        ))),
    };
    let app = test_router(service, SessionLayer::new(db.pool.clone()), true);
    let path = "/en/email-change/recover";
    let response = app.clone().oneshot(req("GET", path, "", "")?).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response
        .headers()
        .get(header::SET_COOKIE)
        .ok_or("missing cookie")?
        .to_str()?
        .split(';')
        .next()
        .ok_or("empty cookie")?
        .to_owned();
    let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
    assert!(html.contains("name=\"current_email\""));
    assert!(!html.contains("name=\"current_password\""));
    let csrf = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .and_then(|v| v.split('"').next())
        .ok_or("missing CSRF")?;
    let form = |proof: &str| {
        format!(
            "current_email=OLD%40example.invalid&email=new%40example.invalid&email_confirmation=new%40example.invalid&proof={proof}"
        )
    };
    let response = app
        .clone()
        .oneshot(req("POST", path, &cookie, &form(&key))?)
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let submit = |proof| {
        req(
            "POST",
            path,
            &cookie,
            &format!("_csrf={csrf}&{}", form(proof)),
        )
    };
    let response = app.clone().oneshot(submit("incorrect")?).await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    let pending: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM account_email_changes)")
        .fetch_one(&db.pool)
        .await?;
    assert!(!pending);

    let response = app.clone().oneshot(submit(&key)?).await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(response.headers()[header::LOCATION], path);
    let response = app.clone().oneshot(submit(&key)?).await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    let mut limited = false;
    for _ in 0..6 {
        let response = app.clone().oneshot(submit("incorrect")?).await?;
        if response.status() == StatusCode::TOO_MANY_REQUESTS {
            limited = true;
            break;
        }
        assert_eq!(response.status(), StatusCode::FOUND);
    }
    assert!(limited);
    let (used, address_changes): (bool, i64) = sqlx::query_as(
        "SELECT used_at IS NOT NULL, (SELECT count(*) FROM account_email_changes)
         FROM account_recovery_keys WHERE account_id=$1",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
    assert!(used);
    assert_eq!(address_changes, 1);
    let mail: String = sqlx::query_scalar(
        "SELECT body FROM account_email_change_mail WHERE recipient='new@example.invalid'",
    )
    .fetch_one(&db.pool)
    .await?;
    let token = mail
        .rsplit('/')
        .next()
        .ok_or("missing confirmation token")?;
    let response = app
        .oneshot(req(
            "POST",
            &format!("/en/email-change/confirm/{token}"),
            &cookie,
            &format!("_csrf={csrf}"),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(response.headers()[header::LOCATION], "/en/login");
    let email: String = sqlx::query_scalar("SELECT email FROM accounts WHERE id=$1")
        .bind(account)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(email, "new@example.invalid");
    db.close().await
}

#[tokio::test]
async fn backup_confirmation_and_removal_preserve_authenticated_settings_flow() -> TestResult {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let id = Uuid::now_v7();
    let raw = "a".repeat(64);
    let csrf = "b".repeat(64);
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,'old@example.invalid',$2,'active','en',now())")
        .bind(id).bind(oteryn_identity::password::hash("test-password")?).execute(&db.pool).await?;
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at) VALUES(sha256($1::bytea),$2,$3,'test',now()+interval '1 hour',now()+interval '2 hours')")
        .bind(raw.as_bytes()).bind(id).bind(&csrf).execute(&db.pool).await?;
    let cookie = format!("{}={raw}", session::COOKIE_NAME);
    let service = Service {
        pool: db.pool.clone(),
        enabled: true,
        origin: "https://portal.example.invalid".into(),
        security: Arc::new(Authority),
    };
    assert_eq!(
        service
            .request(
                id,
                Request {
                    email: "backup@example.invalid".into(),
                    email_confirmation: "backup@example.invalid".into(),
                    current_password: "test-password".into(),
                    proof: "verified-test-proof".into(),
                    backup: true,
                    ..Request::default()
                }
            )
            .await?,
        Outcome::Requested
    );
    let app = test_router(service, SessionLayer::new(db.pool.clone()), false);
    let settings = "/en/account/security/email";
    let mut results = Vec::new();
    for (recipient, action, expected_backup, notice) in [
        (
            "backup@example.invalid",
            "confirm",
            true,
            "Backup email confirmed.",
        ),
        (
            "old@example.invalid",
            "revert",
            false,
            "Backup email removed.",
        ),
    ] {
        let mail: String =
            sqlx::query_scalar("SELECT body FROM account_email_change_mail WHERE recipient=$1")
                .bind(recipient)
                .fetch_one(&db.pool)
                .await?;
        let token = mail.rsplit('/').next().ok_or("missing token")?;
        let path = format!("/en/email-change/{action}/{token}");
        let form = format!("_csrf={csrf}");
        let response = app
            .clone()
            .oneshot(req("POST", &path, &cookie, &form)?)
            .await?;
        let location = response.headers()[header::LOCATION].to_str()?;
        let page = app
            .clone()
            .oneshot(req("GET", location, &cookie, "")?)
            .await?;
        let stored: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM account_backup_emails WHERE account_id=$1)",
        )
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(stored, expected_backup);
        assert_eq!(response.status(), StatusCode::FOUND);
        let status = page.status();
        let html = String::from_utf8(to_bytes(page.into_body(), 100_000).await?.to_vec())?;
        results.push((location.to_owned(), status, html.contains(notice)));
        let response = app
            .clone()
            .oneshot(req("POST", &path, &cookie, &form)?)
            .await?;
        assert_eq!(response.headers()[header::LOCATION], path);
    }
    assert_eq!(
        results,
        vec![(settings.to_owned(), StatusCode::OK, true); 2]
    );
    db.close().await
}

#[tokio::test]
async fn postgres_email_change_without_delivery_preserves_recovery_key_and_session() -> TestResult {
    assert_email_change_delivery_refusal(false).await
}

#[tokio::test]
async fn postgres_configured_email_change_refuses_override_without_portal_sender() -> TestResult {
    const CHILD: &str = "OTERYN_TEST_EMAIL_CHANGE_OVERRIDE_ONLY";
    if std::env::var_os(CHILD).is_some() {
        return assert_email_change_delivery_refusal(true).await;
    }
    let status = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "email_change_http::tests::postgres_configured_email_change_refuses_override_without_portal_sender",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env("OTERYN_ACCOUNT_EMAIL_CHANGE", "true")
        .env("OTERYN_PUBLIC_ORIGIN", "https://portal.example.invalid")
        .env("OTERYN_MFA_KEY", "07".repeat(32))
        .env("OTERYN_SMTP_HOST", "smtp.example.invalid")
        .env("OTERYN_SMTP_USERNAME", "fixture")
        .env("OTERYN_SMTP_PASSWORD", "fixture")
        .env("OTERYN_SMTP_FROM", "security@example.invalid")
        .env_remove("OTERYN_MAIL_FROM")
        .env_remove("OTERYN_SMTP_TLS_MODE")
        .env_remove("OTERYN_SMTP_PORT")
        .status()?;
    assert!(
        status.success(),
        "override-only email change configuration: {status}"
    );
    Ok(())
}

async fn assert_email_change_delivery_refusal(configured: bool) -> TestResult {
    use oteryn_identity::{mfa::Mfa, password};
    use sha2::{Digest, Sha256};

    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL is required")?;
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES('delivery@example.invalid',$1,'active','en',now()) RETURNING id",
    )
    .bind(password::hash("test-password")?)
    .fetch_one(&db.pool)
    .await?;
    let proof = "abcdef123456";
    sqlx::query(
        "INSERT INTO account_recovery_keys(account_id,key_hash,confirmed_at) VALUES($1,$2,now())",
    )
    .bind(id)
    .bind(password::hash(&oteryn_identity::recovery_key::normalize(
        proof,
    ))?)
    .execute(&db.pool)
    .await?;
    let service = Service {
        pool: db.pool.clone(),
        enabled: true,
        origin: "https://portal.example.invalid".into(),
        security: Arc::new(TransactionalSecurity(Mfa::new(db.pool.clone(), [7; 32]))),
    };
    let app = if configured {
        configured_router(db.pool.clone())
    } else {
        test_router(service, SessionLayer::new(db.pool.clone()), false)
    };
    let csrf = "c".repeat(64);
    let signed_in = "a".repeat(64);
    let guest = "b".repeat(64);
    for (cookie, account) in [(&signed_in, Some(id)), (&guest, None)] {
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at)
             VALUES($1,$2,$3,'mail readiness test',now()+interval '1 hour',now()+interval '1 day')",
        )
        .bind(Sha256::digest(cookie.as_bytes()).to_vec())
        .bind(account).bind(&csrf).execute(&db.pool).await?;
    }
    for (path, cookie) in [
        ("/en/account/security/email", &signed_in),
        ("/en/email-change/recover", &guest),
        ("/pl/account/security/email", &signed_in),
        ("/pl/email-change/recover", &guest),
    ] {
        let form = format!(
            "_csrf={csrf}&current_email=delivery%40example.invalid&email=new%40example.invalid&email_confirmation=new%40example.invalid&current_password=test-password&recovery=true&proof={proof}"
        );
        let response = app
            .clone()
            .oneshot(req(
                "POST",
                path,
                &format!("__Host-oteryn_session={cookie}"),
                &form,
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
    }
    assert!(sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT FROM account_recovery_keys WHERE account_id=$1 AND used_at IS NULL)
           AND EXISTS(SELECT FROM web_sessions WHERE account_id=$1)
           AND NOT EXISTS(SELECT FROM account_email_changes WHERE account_id=$1)
           AND NOT EXISTS(SELECT FROM account_email_change_mail)"
    ).bind(id).fetch_one(&db.pool).await?);
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn browser_email_change_and_revert_complete_with_login_disabled() -> TestResult {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let id: Uuid = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES('old@example.invalid',$1,'active','en',now()) RETURNING id")
        .bind(oteryn_identity::password::hash("test-password")?).fetch_one(&db.pool).await?;
    let service = Service {
        pool: db.pool.clone(),
        enabled: true,
        origin: "https://portal.example.invalid".into(),
        security: Arc::new(Authority),
    };
    let outcome = service
        .request(
            id,
            Request {
                email: "new@example.invalid".into(),
                email_confirmation: "new@example.invalid".into(),
                current_password: "test-password".into(),
                proof: "verified-test-proof".into(),
                recovery: true,
                backup: false,
            },
        )
        .await?;
    assert_eq!(outcome, Outcome::Requested);
    let app = router(service, SessionLayer::new(db.pool.clone()), true)
        .layer(Extension(BrowserLogin(false)));
    for (recipient, action, message) in [
        ("new@example.invalid", "confirm", "Email updated."),
        ("old@example.invalid", "revert", "Email change reverted."),
    ] {
        let mail: String =
            sqlx::query_scalar("SELECT body FROM account_email_change_mail WHERE recipient=$1")
                .bind(recipient)
                .fetch_one(&db.pool)
                .await?;
        let token = mail.rsplit('/').next().ok_or("missing token")?;
        let path = format!("/en/email-change/{action}/{token}");
        let response = app.clone().oneshot(req("GET", &path, "", "")?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = response.headers()[header::SET_COOKIE]
            .to_str()?
            .split(';')
            .next()
            .ok_or("missing cookie")?
            .to_owned();
        let html = String::from_utf8(to_bytes(response.into_body(), 100000).await?.to_vec())?;
        let csrf = html
            .split("name=\"_csrf\" value=\"")
            .nth(1)
            .and_then(|part| part.split('"').next())
            .ok_or("missing CSRF")?;
        let refused = app
            .clone()
            .oneshot(req("POST", &path, &cookie, "")?)
            .await?;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        let success = app
            .clone()
            .oneshot(req("POST", &path, &cookie, &format!("_csrf={csrf}"))?)
            .await?;
        assert_eq!(success.status(), StatusCode::OK);
        assert!(!success.headers().contains_key(header::LOCATION));
        assert_eq!(success.headers()[header::CACHE_CONTROL], "no-store");
        let html = String::from_utf8(to_bytes(success.into_body(), 100000).await?.to_vec())?;
        assert!(html.contains(message));
        assert!(!html.contains(token));
    }
    db.close().await
}

#[tokio::test]
async fn postgres_configured_email_change_uses_shared_sender() -> TestResult {
    const CHILD: &str = "OTERYN_TEST_EMAIL_CHANGE_SHARED_SENDER";
    const TEST: &str =
        "email_change_http::tests::postgres_configured_email_change_uses_shared_sender";
    if let Ok(expected) = std::env::var("OTERYN_TEST_EMAIL_CHANGE_SEND_COUNT") {
        let options: sqlx::postgres::PgConnectOptions =
            std::env::var("PORTAL_TEST_DATABASE_URL")?.parse()?;
        let schema = std::env::var("OTERYN_TEST_EMAIL_CHANGE_SCHEMA")?;
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_with(options.options([("search_path", schema)]))
            .await?;
        let mut worker = Worker::configured(pool)?.ok_or("email change worker disabled")?;
        let sender = Arc::new(oteryn_notify::CaptureSender::default());
        worker.sender = sender.clone();
        worker.tick().await?;
        assert_eq!(
            sender
                .emails
                .lock()
                .map_err(|_| "capture lock poisoned")?
                .len(),
            expected.parse::<usize>()?
        );
        return Ok(());
    }
    if std::env::var_os(CHILD).is_none() {
        // Use process-local configuration without mutating the test runner's environment.
        for enabled in ["false", "true"] {
            let status = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, "1")
                .env("OTERYN_ACCOUNT_EMAIL_CHANGE", enabled)
                .env("OTERYN_PUBLIC_ORIGIN", "https://portal.example.invalid")
                .env("OTERYN_MFA_KEY", "07".repeat(32))
                .env("OTERYN_MAIL_FROM", "portal@example.invalid")
                .env("OTERYN_SMTP_HOST", "smtp.example.invalid")
                .env("OTERYN_SMTP_USERNAME", "fixture")
                .env("OTERYN_SMTP_PASSWORD", "fixture")
                .env_remove("OTERYN_SMTP_FROM")
                .env_remove("OTERYN_SMTP_TLS_MODE")
                .env_remove("OTERYN_SMTP_PORT")
                .status()?;
            assert!(status.success(), "email change enabled={enabled}: {status}");
        }
        return Ok(());
    }

    oteryn_notify::smtp::AccountMail::configured().map_err(std::io::Error::other)?;
    let enabled = std::env::var("OTERYN_ACCOUNT_EMAIL_CHANGE").as_deref() == Ok("true");
    for language in ["en", "pl"] {
        let overview = oteryn_identity::navigation::overview_actions(language, false, false);
        assert_eq!(
            overview
                .iter()
                .any(|link| link.section == "account-email-change"),
            enabled
        );
    }
    if !enabled {
        let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
        assert!(Worker::configured(pool.clone())?.is_none());
        let app = configured_router(pool);
        for language in ["en", "pl"] {
            for route in ["account/security/email", "email-change/recover"] {
                let path = format!("/{language}/{route}");
                for method in ["GET", "POST"] {
                    assert_eq!(
                        app.clone()
                            .oneshot(req(method, &path, "", "")?)
                            .await?
                            .status(),
                        StatusCode::NOT_FOUND
                    );
                }
            }
        }
        return Ok(());
    }

    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let app = configured_router(db.pool.clone());
    let password = "test-password";
    let hash = oteryn_identity::password::hash(password)?;
    let proof = "abcdef123456";
    let proof_hash =
        oteryn_identity::password::hash(&oteryn_identity::recovery_key::normalize(proof))?;
    for (language, subject) in [
        ("en", "Email security"),
        ("pl", "Bezpieczeństwo adresu e-mail"),
    ] {
        let old = format!("old-{language}@example.invalid");
        let new = format!("new-{language}@example.invalid");
        let account: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
             VALUES($1,$2,'active',$3,now()) RETURNING id",
        )
        .bind(&old)
        .bind(&hash)
        .bind(language)
        .fetch_one(&db.pool)
        .await?;
        sqlx::query("INSERT INTO account_recovery_keys(account_id,key_hash,confirmed_at) VALUES($1,$2,now())")
            .bind(account).bind(&proof_hash).execute(&db.pool).await?;
        let raw = format!("{:064x}", account.as_u128());
        let csrf = "c".repeat(64);
        sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at)
                     VALUES(sha256($1::bytea),$2,$3,'test',now()+interval '1 hour',now()+interval '2 hours')")
            .bind(raw.as_bytes()).bind(account).bind(&csrf).execute(&db.pool).await?;
        let path = format!("/{language}/account/security/email");
        let cookie = format!("{}={raw}", session::COOKIE_NAME);
        let form = |confirmation: &str| {
            serde_urlencoded::to_string([
                ("email", new.as_str()),
                ("email_confirmation", confirmation),
                ("current_password", password),
                ("proof", proof),
                ("recovery", "true"),
            ])
        };
        let valid = form(&new)?;
        let bad = form(&old)?;
        let post = |body: &str| req("POST", &path, &cookie, body);
        assert_eq!(
            app.clone().oneshot(post(&valid)?).await?.status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            app.clone()
                .oneshot(post(&format!("_csrf={csrf}&{bad}"))?)
                .await?
                .status(),
            StatusCode::FOUND
        );
        assert!(sqlx::query_scalar::<_, bool>(
            "SELECT used_at IS NULL AND NOT EXISTS(SELECT FROM account_email_changes WHERE account_id=$1)
             FROM account_recovery_keys WHERE account_id=$1",
        ).bind(account).fetch_one(&db.pool).await?);
        assert_eq!(
            app.clone()
                .oneshot(post(&format!("_csrf={csrf}&{valid}"))?)
                .await?
                .status(),
            StatusCode::FOUND
        );
        let mail: Vec<(String, String)> = sqlx::query_as(
            "SELECT m.recipient,m.subject FROM account_email_change_mail m
             JOIN account_email_changes c ON c.id=m.change_id WHERE c.account_id=$1
             ORDER BY m.recipient",
        )
        .bind(account)
        .fetch_all(&db.pool)
        .await?;
        assert_eq!(
            mail,
            vec![(new, subject.to_owned()), (old, subject.to_owned())]
        );
    }

    // Start a separate worker process, then restart it against the same mail queue.
    let schema: String = sqlx::query_scalar("SELECT current_schema()")
        .fetch_one(&db.pool)
        .await?;
    for expected in ["4", "0"] {
        let status = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", TEST, "--nocapture"])
            .env("OTERYN_TEST_EMAIL_CHANGE_SCHEMA", &schema)
            .env("OTERYN_TEST_EMAIL_CHANGE_SEND_COUNT", expected)
            .status()?;
        assert!(
            status.success(),
            "worker expecting {expected} sends: {status}"
        );
    }
    let delivered: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM account_email_change_mail WHERE delivered_at IS NOT NULL AND body=''",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(delivered, 4);
    db.close().await
}
