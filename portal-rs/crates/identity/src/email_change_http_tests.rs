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
#[tokio::test]
async fn disabled_routes_are_absent() -> TestResult {
    let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
    let service = Service {
        pool: pool.clone(),
        enabled: false,
        origin: "https://portal.example.invalid".into(),
        security: Arc::new(DenySecurity),
    };
    let app = router(service, SessionLayer::new(pool), false);
    for (method, path) in [
        ("GET", "/en/account/security/email"),
        ("GET", "/pl/account/security/email"),
        ("POST", "/en/account/security/email/manage"),
        ("POST", "/pl/account/security/email/manage"),
        ("GET", "/en/email-change/recover"),
        ("GET", "/pl/email-change/recover"),
    ] {
        assert_eq!(
            app.clone()
                .oneshot(req(method, path, "", "")?)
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
    let app = router(service, SessionLayer::new(db.pool.clone()), false);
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
type SecurityFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool, sqlx::Error>> + Send + 'a>>;
impl Security for Authority {
    fn proof<'a>(
        &'a self,
        _: &'a mut sqlx::PgConnection,
        _: Uuid,
        _: bool,
        proof: &'a str,
    ) -> SecurityFuture<'a> {
        Box::pin(async move { Ok(proof == "verified-test-proof") })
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
    let app = router(service, SessionLayer::new(db.pool.clone()), false);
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
    let app = router(service, SessionLayer::new(db.pool.clone()), true);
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
    let app = router(service, SessionLayer::new(db.pool.clone()), false);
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
    let app = router(service, SessionLayer::new(db.pool.clone()), false);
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
        ("/en/account/security/email", signed_in),
        ("/en/email-change/recover", guest),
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

#[derive(Debug)]
struct FailedDestination;
impl oteryn_notify::EmailSender for FailedDestination {
    fn send<'a>(&'a self, email: &'a oteryn_notify::Email) -> oteryn_notify::NotifyFuture<'a, ()> {
        Box::pin(async move {
            if email.recipient == "unreachable@example.invalid" {
                Err("permanent mailbox refusal".into())
            } else {
                Ok(())
            }
        })
    }
}

#[tokio::test]
async fn postgres_signed_out_recovery_retries_failed_delivery_with_same_key_in_polish() -> TestResult
{
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES('old@example.invalid',$1,'active','pl',now()) RETURNING id",
    )
    .bind(oteryn_identity::password::hash("test-password")?)
    .fetch_one(&db.pool)
    .await?;
    let mut keys = oteryn_identity::recovery_key::RecoveryKeys::new(db.pool.clone());
    keys.enabled = oteryn_identity::recovery_key::Enabled(true);
    let key = keys.generate(account, "test-password").await?;
    keys.confirm(account, "test-password", &key).await?;
    let service = change_service(&db.pool);
    let app = || router(service.clone(), SessionLayer::new(db.pool.clone()), true);
    let path = "/pl/email-change/recover";
    let page = app().oneshot(req("GET", path, "", "")?).await?;
    let cookie = page.headers()[header::SET_COOKIE]
        .to_str()?
        .split(';')
        .next()
        .ok_or("missing cookie")?
        .to_owned();
    let html = String::from_utf8(to_bytes(page.into_body(), 100_000).await?.to_vec())?;
    assert!(html.contains("użyj tutaj tego samego klucza"));
    let csrf = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .and_then(|v| v.split('"').next())
        .ok_or("missing csrf")?;
    let form = |target: &str, proof: &str| {
        serde_urlencoded::to_string([
            ("_csrf", csrf),
            ("current_email", "old@example.invalid"),
            ("email", target),
            ("email_confirmation", target),
            ("proof", proof),
        ])
    };
    let bad = "unreachable@example.invalid";
    let corrected = "corrected@example.invalid";
    assert_eq!(
        app()
            .oneshot(req("POST", path, &cookie, &form(bad, &key)?)?)
            .await?
            .status(),
        StatusCode::FOUND
    );
    let old_body: String =
        sqlx::query_scalar("SELECT body FROM account_email_change_mail WHERE recipient=$1")
            .bind(bad)
            .fetch_one(&db.pool)
            .await?;
    let old_token = old_body.rsplit('/').next().ok_or("missing old token")?;

    let worker = || Worker {
        service: service.clone(),
        sender: Arc::new(FailedDestination),
    };
    for _ in 0..3 {
        worker().tick().await?;
        sqlx::query(
            "UPDATE account_email_change_mail SET next_attempt_at=now() WHERE recipient=$1",
        )
        .bind(bad)
        .execute(&db.pool)
        .await?;
    }
    let attempts: i32 = sqlx::query_scalar(
        "SELECT delivery_attempts FROM account_email_change_mail WHERE recipient=$1",
    )
    .bind(bad)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(attempts, 3);

    for proof in ["wrong-key", key.as_str(), key.as_str()] {
        assert_eq!(
            app()
                .oneshot(req("POST", path, &cookie, &form(corrected, proof)?)?)
                .await?
                .status(),
            StatusCode::FOUND
        );
        let current: (String, i32) =
            sqlx::query_as("SELECT new_email,recovery_retries FROM account_email_changes")
                .fetch_one(&db.pool)
                .await?;
        assert_eq!(
            current,
            if proof == "wrong-key" {
                (bad.into(), 0)
            } else {
                (corrected.into(), 1)
            }
        );
    }
    let body: String =
        sqlx::query_scalar("SELECT body FROM account_email_change_mail WHERE recipient=$1")
            .bind(corrected)
            .fetch_one(&db.pool)
            .await?;
    let token = body.rsplit('/').next().ok_or("missing corrected token")?;
    worker().tick().await?;
    let status: (bool, bool, i64) = sqlx::query_as(
        "SELECT (SELECT delivered_at IS NOT NULL FROM account_email_change_mail WHERE recipient=$1),
                (SELECT body='' FROM account_email_change_mail WHERE recipient=$2),
                (SELECT count(*) FROM account_recovery_key_events WHERE account_id=$3 AND kind='used')",
    ).bind(corrected).bind(bad).bind(account).fetch_one(&db.pool).await?;
    assert_eq!(status, (true, true, 1));
    let submit_token = |token| {
        req(
            "POST",
            &format!("/pl/email-change/confirm/{token}"),
            &cookie,
            &format!("_csrf={csrf}"),
        )
    };
    assert_ne!(
        app().oneshot(submit_token(old_token)?).await?.headers()[header::LOCATION],
        "/pl/login"
    );
    assert_eq!(
        app().oneshot(submit_token(token)?).await?.headers()[header::LOCATION],
        "/pl/login"
    );
    assert_ne!(
        app().oneshot(submit_token(token)?).await?.headers()[header::LOCATION],
        "/pl/login"
    );
    let durable: (String, i64, i64) = sqlx::query_as(
        "SELECT email, (SELECT count(*) FROM account_email_changes),
            (SELECT count(*) FROM account_email_changes WHERE applied_at IS NOT NULL) FROM accounts WHERE id=$1",
    ).bind(account).fetch_one(&db.pool).await?;
    assert_eq!(durable, (corrected.into(), 1, 1));
    db.close().await
}

fn change_service(pool: &PgPool) -> Service {
    Service {
        pool: pool.clone(),
        enabled: true,
        origin: "https://portal.example.invalid".into(),
        security: Arc::new(TransactionalSecurity(oteryn_identity::mfa::Mfa::new(
            pool.clone(),
            [9; 32],
        ))),
    }
}

async fn email_owner(
    pool: &PgPool,
    email: &str,
    session_token: char,
) -> Result<(Uuid, String, String, String), Box<dyn std::error::Error>> {
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES($1,$2,'active','en',now()) RETURNING id",
    )
    .bind(email)
    .bind(oteryn_identity::password::hash("test-password")?)
    .fetch_one(pool)
    .await?;
    let mfa = oteryn_identity::mfa::Mfa::new(pool.clone(), [9; 32]);
    let enrollment = mfa
        .enroll(account, "test-password")
        .await?
        .ok_or("enroll refused")?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let secret = totp_rs::Secret::Encoded(enrollment.secret).to_bytes()?;
    let totp = totp_rs::TOTP::new(totp_rs::Algorithm::SHA1, 6, 1, 30, secret)?;
    mfa.confirm(account, "test-password", &totp.generate(now - 30))
        .await?
        .ok_or("confirm refused")?;
    let token = session_token.to_string().repeat(64);
    let csrf = if session_token == 'a' { "c" } else { "d" }.repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at) VALUES(sha256($1::bytea),$2,$3,'fixture',now()+interval '1 hour',now()+interval '2 hours')")
        .bind(token.as_bytes()).bind(account).bind(&csrf).execute(pool).await?;
    Ok((
        account,
        format!("{}={token}", session::COOKIE_NAME),
        csrf,
        totp.generate(now),
    ))
}

async fn legacy_pending(
    pool: &PgPool,
    account: Uuid,
    old: &str,
    new: &str,
    kind: &str,
) -> Result<(Uuid, String), sqlx::Error> {
    let confirm = format!("{:064x}", Uuid::now_v7().as_u128());
    let change = sqlx::query_scalar(
        "INSERT INTO account_email_changes(account_id,kind,old_email,new_email,confirmation_hash,
           revert_hash,immediate,confirmed_at,apply_after,expires_at,revert_until)
         VALUES($1,$2,$3,$4,sha256($5::bytea),sha256($6::bytea),false,
                CASE WHEN $2='primary' THEN now() ELSE NULL END,
                now()+interval '6 days',now()+interval '7 days',now()+interval '29 days')
         RETURNING id",
    )
    .bind(account)
    .bind(kind)
    .bind(old)
    .bind(new)
    .bind(confirm.as_bytes())
    .bind(Uuid::now_v7().as_bytes().as_slice())
    .fetch_one(pool)
    .await?;
    Ok((change, confirm))
}

fn owner_action(
    csrf: &str,
    action: &str,
    target: &str,
    proof: &str,
) -> Result<String, serde_urlencoded::ser::Error> {
    serde_urlencoded::to_string([
        ("_csrf", csrf),
        ("action", action),
        ("target", target),
        ("current_password", "test-password"),
        ("proof", proof),
    ])
}

#[tokio::test]
async fn postgres_owner_cancels_confirmed_pending_change_with_csrf_and_fresh_proof() -> TestResult {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let (account, cookie, csrf, proof) =
        email_owner(&db.pool, "owner@example.invalid", 'a').await?;
    let (other, staff_cookie, staff_csrf, staff_proof) =
        email_owner(&db.pool, "staff@example.invalid", 'b').await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(other).execute(&db.pool).await?;
    let (change, _) = legacy_pending(
        &db.pool,
        account,
        "owner@example.invalid",
        "blocked@example.invalid",
        "primary",
    )
    .await?;
    let service = change_service(&db.pool);
    let app = router(service.clone(), SessionLayer::new(db.pool.clone()), false);
    let page = "/en/account/security/email";
    let path = "/en/account/security/email/manage";
    let html = |r: Response| async move {
        Ok::<_, Box<dyn std::error::Error>>(String::from_utf8(
            to_bytes(r.into_body(), 100_000).await?.to_vec(),
        )?)
    };
    let owner = html(app.clone().oneshot(req("GET", page, &cookie, "")?).await?).await?;
    assert!(owner.contains("blocked@example.invalid"));
    assert!(owner.contains("Confirmed. Waiting for the change to take effect."));
    assert!(owner.contains("Cancel this change"));
    let staff = html(
        app.clone()
            .oneshot(req("GET", page, &staff_cookie, "")?)
            .await?,
    )
    .await?;
    assert!(!staff.contains("blocked@example.invalid"));

    let change = change.to_string();
    let rightful = owner_action(&csrf, "cancel", &change, &proof)?;
    assert_eq!(
        app.clone()
            .oneshot(req("POST", path, &cookie, "action=cancel")?)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    let cancelled = || {
        sqlx::query_scalar::<_, bool>(
            "SELECT cancelled_at IS NOT NULL FROM account_email_changes WHERE id=$1::uuid",
        )
        .bind(&change)
        .fetch_one(&db.pool)
    };
    for (cookie, form) in [
        (
            &staff_cookie,
            owner_action(&staff_csrf, "cancel", &change, &staff_proof)?,
        ),
        (
            &cookie,
            owner_action(&csrf, "cancel", &change, "bad-proof")?,
        ),
    ] {
        assert_eq!(
            app.clone()
                .oneshot(req("POST", path, cookie, &form)?)
                .await?
                .status(),
            StatusCode::FOUND
        );
        assert!(!cancelled().await?);
    }
    assert_eq!(
        app.clone()
            .oneshot(req("POST", path, &cookie, &rightful)?)
            .await?
            .headers()[header::LOCATION],
        page
    );
    assert!(cancelled().await?);
    app.clone()
        .oneshot(req("POST", path, &cookie, &rightful)?)
        .await?;
    assert!(
        !html(app.oneshot(req("GET", page, &cookie, "")?).await?)
            .await?
            .contains("blocked@example.invalid")
    );
    sqlx::query("UPDATE account_email_changes SET apply_after=now()")
        .execute(&db.pool)
        .await?;
    assert_eq!(service.apply_due().await?, 0);
    let audit: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE actor=$1 AND action='identity.email_change_cancelled'")
        .bind(account).fetch_one(&db.pool).await?;
    assert_eq!(audit, 1);
    db.close().await
}

#[tokio::test]
async fn postgres_owner_removes_expired_backup_and_invalidates_pending_backup_link_in_polish()
-> TestResult {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let (account, cookie, csrf, proof) = email_owner(&db.pool, "old@example.invalid", 'a').await?;
    let (old_change, _) = legacy_pending(
        &db.pool,
        account,
        "old@example.invalid",
        "verified@example.invalid",
        "backup",
    )
    .await?;
    sqlx::query(
        "WITH c AS (UPDATE account_email_changes SET revert_until=now()-interval '1 day',
               applied_at=now()-interval '31 days',prior_backup_email='historical@example.invalid',
               prior_backup_verified_at=now()-interval '32 days' WHERE id=$1 RETURNING *)
         INSERT INTO account_backup_emails(account_id,email,verified_at)
         SELECT account_id,new_email,applied_at FROM c",
    )
    .bind(old_change)
    .execute(&db.pool)
    .await?;
    let (_, confirm) = legacy_pending(
        &db.pool,
        account,
        "old@example.invalid",
        "next-backup@example.invalid",
        "backup",
    )
    .await?;
    let service = change_service(&db.pool);
    let app = router(service.clone(), SessionLayer::new(db.pool.clone()), false);
    let page = "/pl/account/security/email";
    let path = "/pl/account/security/email/manage";
    let response = app.clone().oneshot(req("GET", page, &cookie, "")?).await?;
    let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
    assert!(html.contains("verified@example.invalid"));
    assert!(html.contains("Usuń zapasowy adres e-mail"));
    let version = service
        .settings(account)
        .await?
        .backup
        .ok_or("missing backup")?
        .version;
    for (target, proof) in [
        ("stale-version", proof.as_str()),
        (version.as_str(), "bad-proof"),
    ] {
        app.clone()
            .oneshot(req(
                "POST",
                path,
                &cookie,
                &owner_action(&csrf, "remove_backup", target, proof)?,
            )?)
            .await?;
        assert!(oteryn_identity::email_change::confirmed_backup(&db.pool, account).await?);
    }
    let form = owner_action(&csrf, "remove_backup", &version, &proof)?;
    let response = app
        .clone()
        .oneshot(req("POST", path, &cookie, &form)?)
        .await?;
    assert_eq!(response.headers()[header::LOCATION], page);
    assert!(!oteryn_identity::email_change::confirmed_backup(&db.pool, account).await?);
    let response = app.clone().oneshot(req("GET", page, &cookie, "")?).await?;
    let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
    assert!(html.contains("Zapasowy adres e-mail został usunięty."));
    assert!(!html.contains("verified@example.invalid"));
    let response = app
        .oneshot(req(
            "POST",
            &format!("/pl/email-change/confirm/{confirm}"),
            &cookie,
            &format!("_csrf={csrf}"),
        )?)
        .await?;
    assert_ne!(response.headers()[header::LOCATION], page);
    let (backup, history, audit): (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM account_backup_emails WHERE account_id=$1),
                (SELECT count(*) FROM account_email_changes WHERE account_id=$1 AND prior_backup_email IS NOT NULL),
                (SELECT count(*) FROM audit_log WHERE actor=$1 AND action='identity.backup_email_removed')",
    ).bind(account).fetch_one(&db.pool).await?;
    assert_eq!((backup, history, audit), (0, 0, 1));
    db.close().await
}
