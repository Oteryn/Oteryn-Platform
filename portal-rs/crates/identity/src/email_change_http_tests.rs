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
fn test_router(service: Service, sessions: SessionLayer) -> Router {
    router(service, sessions).layer(Extension(BrowserLogin(true)))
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
    let app = test_router(service, SessionLayer::new(pool));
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
async fn signed_out_email_settings_require_enabled_browser_login() -> TestResult {
    let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
    let service = Service {
        pool: pool.clone(),
        enabled: true,
        origin: "https://portal.example.invalid".into(),
        security: Arc::new(DenySecurity),
    };
    let app = router(service, SessionLayer::new(pool));
    let path = "/en/account/security/email";
    let refused = app
        .clone()
        .layer(Extension(BrowserLogin(false)))
        .oneshot(req("GET", path, "", "")?)
        .await?;
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
    assert!(!refused.headers().contains_key(header::LOCATION));

    let redirected = app
        .layer(Extension(BrowserLogin(true)))
        .oneshot(req("GET", path, "", "")?)
        .await?;
    assert_eq!(redirected.status(), StatusCode::FOUND);
    assert_eq!(redirected.headers()[header::LOCATION], "/en/login");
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
    let app = test_router(service, SessionLayer::new(db.pool.clone()));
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
    let db = database::Database::open_ready()
        .await?
        .ok_or("PostgreSQL required")?;
    let id = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,'old@example.invalid',$2,'active','en',now())").bind(id).bind(oteryn_identity::password::hash("test-password")?).execute(&db.pool).await?;
    let service = Service {
        pool: db.pool.clone(),
        enabled: true,
        origin: "https://portal.example.invalid".into(),
        security: Arc::new(Authority),
    };
    let app = test_router(service.clone(), SessionLayer::new(db.pool.clone()))
        .fallback(oteryn_web::redirects::redirect);
    let raw = "b".repeat(64);
    let csrf = "c".repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) SELECT sha256($1::bytea),id,$3,'test',now()+interval '1 hour',now()+interval '2 hours',native_security_generation FROM accounts WHERE id=$2")
        .bind(raw.as_bytes()).bind(id).bind(&csrf).execute(&db.pool).await?;
    let cookie = format!("{}={raw}", session::COOKIE_NAME);
    let settings = "/en/account/security/email";
    let recover = "/en/email-change/recover";
    for (proof, target) in [("invalid", settings), ("verified-test-proof", recover)] {
        let form = format!(
            "_csrf={csrf}&email=new%40example.invalid&email_confirmation=new%40example.invalid&current_password=test-password&recovery=true&proof={proof}"
        );
        let response = app
            .clone()
            .oneshot(req("POST", settings, &cookie, &form)?)
            .await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(response.headers()[header::LOCATION], target);
        assert!(!response.headers().contains_key(header::SET_COOKIE));
    }
    let response = app
        .clone()
        .oneshot(req("GET", recover, &cookie, "")?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().contains_key(header::SET_COOKIE));
    let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
    assert!(html.contains("Check your new email address for the confirmation link."));
    let mail: String = sqlx::query_scalar(
        "SELECT body FROM account_email_change_mail WHERE recipient='new@example.invalid'",
    )
    .fetch_one(&db.pool)
    .await?;
    let token = mail
        .rsplit('/')
        .next()
        .ok_or("missing confirmation token")?;
    let mailed_path = format!("/email-change/confirm/{token}");
    let paused = router(
        Service {
            enabled: false,
            ..service.clone()
        },
        SessionLayer::new(db.pool.clone()),
    )
    .fallback(oteryn_web::redirects::redirect);
    for prefix in ["", "/pl", "/en"] {
        for action in ["confirm", "revert"] {
            let link = format!("{prefix}/email-change/{action}/{token}");
            for method in ["GET", "POST"] {
                let response = paused.clone().oneshot(req(method, &link, "", "")?).await?;
                assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
                assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
                assert!(!response.headers().contains_key(header::LOCATION));
            }
        }
    }
    assert_eq!(
        paused
            .oneshot(req("GET", &format!("{mailed_path}/extra"), "", "")?)
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    let path = format!("/en{mailed_path}");
    let app = test_router(service, SessionLayer::new(db.pool.clone()))
        .fallback(oteryn_web::redirects::redirect);
    let resumed = app
        .clone()
        .oneshot(req("GET", &mailed_path, "", "")?)
        .await?;
    assert_eq!(resumed.status(), StatusCode::OK);
    assert_eq!(resumed.headers()[header::CACHE_CONTROL], "no-store");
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
    let Some(db) = database::Database::open_ready().await? else {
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
    let app = test_router(service, SessionLayer::new(db.pool.clone()));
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
    // Leave time in the hourly window for both the source-window wait and the burst.
    oteryn_db::test_support::wait_for_rate_window(
        &db.pool,
        oteryn_web::ratelimit::NamedPolicy::IdentityRecoveryKeyUse.window_seconds(),
        90,
    )
    .await?;
    oteryn_db::test_support::wait_for_rate_window(
        &db.pool,
        oteryn_web::ratelimit::NamedPolicy::IdentityAnonymousSource.window_seconds(),
        30,
    )
    .await?;
    // The waits can outlast the presence sessions' idle timeout.
    let _presence = db.advertise_email_change().await?;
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
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) SELECT sha256($1::bytea),id,$3,'test',now()+interval '1 hour',now()+interval '2 hours',native_security_generation FROM accounts WHERE id=$2")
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
    let app = test_router(service, SessionLayer::new(db.pool.clone()));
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
    let app = test_router(service, SessionLayer::new(db.pool.clone()));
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
        let response = app
            .clone()
            .oneshot(req(
                "GET",
                path,
                &format!("__Host-oteryn_session={cookie}"),
                "",
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
        assert!(html.contains("We can’t send email right now."));
        assert!(!html.contains("name=\"email\""));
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
    let app =
        router(service, SessionLayer::new(db.pool.clone())).layer(Extension(BrowserLogin(false)));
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
async fn pending_email_correction_and_primary_revert_share_address_without_deadlock() -> TestResult
{
    const CHILD: &str = "OTERYN_TEST_EMAIL_AUTHORITY_CONTENTION_CHILD";
    if std::env::var_os(CHILD).is_none() {
        for flag in ["true", "false"] {
            let status = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "email_change_http::tests::pending_email_correction_and_primary_revert_share_address_without_deadlock",
                ])
                .env(CHILD, "1")
                .env("PORTAL_ADMIN_DELIVERY_DISPOSITIONS_ENABLED", flag)
                .status()?;
            assert!(
                status.success(),
                "contention with delivery dispositions {flag}"
            );
        }
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let token = "a".repeat(64);
    let owner: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES('changed@example.test','unused','active','en',now()-interval '2 days')
         RETURNING id",
    )
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "INSERT INTO account_email_changes
            (account_id,kind,old_email,new_email,confirmation_hash,revert_hash,immediate,
             created_at,confirmed_at,applied_at,apply_after,expires_at,revert_until,
             previous_backup_email,previous_backup_verified_at)
         VALUES
            ($1,'primary','original@example.test','changed@example.test',
             decode(repeat('01',32),'hex'),$2,true,now()-interval '3 days',
             now()-interval '2 days',(SELECT email_verified_at FROM accounts WHERE id=$1),
             now()-interval '3 days',
             now()+interval '1 day',now()+interval '1 day',NULL,NULL),
            ($1,'backup','changed@example.test','latest-backup@example.test',
             decode(repeat('02',32),'hex'),decode(repeat('03',32),'hex'),false,
             now()-interval '1 day',now()-interval '1 day',now()-interval '1 day',
             now()-interval '1 day',now()+interval '1 day',now()+interval '1 day',
             'shared@example.test',now()-interval '4 days')",
    )
    .bind(owner)
    .bind(oteryn_identity::verify::token_hash(&token))
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO account_backup_emails(account_id,email,verified_at)
         SELECT account_id,new_email,applied_at FROM account_email_changes
         WHERE account_id=$1 AND kind='backup'",
    )
    .bind(owner)
    .execute(pool)
    .await?;
    let pending: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,locale)
         VALUES('pending@example.test',$1,'en') RETURNING id",
    )
    .bind(oteryn_identity::password::hash("test-password")?)
    .fetch_one(pool)
    .await?;

    let correction = oteryn_web::router(oteryn_web::AppState { db: pool.clone() }, "static").layer(
        Extension(oteryn_identity::consents::FeatureFlags::from([
            "pending-signup-email-correction".to_owned(),
        ])),
    );
    let revert = test_router(
        Service {
            pool: pool.clone(),
            enabled: true,
            origin: "https://portal.example.test".into(),
            security: Arc::new(TransactionalSecurity(oteryn_identity::mfa::Mfa::new(
                pool.clone(),
                [0; 32],
            ))),
        },
        SessionLayer::new(pool.clone()),
    );
    let revert_path = format!("/en/email-change/revert/{token}");
    let mut requests = Vec::new();
    for (app, path, fields) in [
        (
            correction,
            "/en/verify-email/correct",
            "email=pending%40example.test&new_email=shared%40example.test&password=test-password&",
        ),
        (revert, revert_path.as_str(), ""),
    ] {
        let form = app.clone().oneshot(req("GET", path, "", "")?).await?;
        assert_eq!(form.status(), StatusCode::OK);
        let cookie = form.headers()[header::SET_COOKIE]
            .to_str()?
            .split(';')
            .next()
            .ok_or("missing cookie")?
            .to_owned();
        let html = to_bytes(form.into_body(), 100_000).await?;
        let csrf = std::str::from_utf8(&html)?
            .split_once("name=\"_csrf\" value=\"")
            .and_then(|(_, tail)| tail.split_once('"'))
            .ok_or("missing CSRF")?
            .0;
        requests.push(app.oneshot(req(
            "POST",
            path,
            &cookie,
            &format!("{fields}_csrf={csrf}"),
        )?));
    }
    let [correction, revert]: [_; 2] = requests.try_into().map_err(|_| "expected two requests")?;

    // Queue correction on the shared address, then queue revert behind either
    // correction itself (authority fence) or its address claim.
    let mut gate = pool.begin().await?;
    oteryn_identity::accounts::claim_lock(&mut gate, "shared@example.test").await?;
    let gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await?;
    let correction = tokio::spawn(correction);
    let correction_pid = blocked_email_writer(pool, &[gate_pid], gate_pid).await?;
    let revert = tokio::spawn(revert);
    blocked_email_writer(pool, &[gate_pid, correction_pid], correction_pid).await?;
    gate.commit().await?;

    let correction = correction.await??;
    let revert = revert.await??;
    assert_eq!(correction.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        correction.headers()[header::LOCATION],
        "/en/register/check-inbox"
    );
    assert_eq!(revert.status(), StatusCode::FOUND);
    assert_eq!(revert.headers()[header::LOCATION], "/en/login");
    let state: (String, String, bool) = sqlx::query_as(
        "SELECT a.email, p.email,
            NOT EXISTS (SELECT FROM account_backup_emails WHERE account_id=a.id)
         FROM accounts a CROSS JOIN accounts p WHERE a.id=$1 AND p.id=$2",
    )
    .bind(owner)
    .bind(pending)
    .fetch_one(pool)
    .await?;
    assert_eq!(
        state,
        (
            "original@example.test".into(),
            "shared@example.test".into(),
            true
        )
    );
    db.close().await
}

async fn blocked_email_writer(
    pool: &PgPool,
    blockers: &[i32],
    excluded: i32,
) -> Result<i32, Box<dyn std::error::Error>> {
    Ok(
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if let Some(pid) = sqlx::query_scalar(
                    "SELECT pid FROM pg_stat_activity
                 WHERE pid<>$2 AND wait_event_type='Lock'
                 AND pg_blocking_pids(pid) && $1",
                )
                .bind(blockers)
                .bind(excluded)
                .fetch_optional(pool)
                .await?
                {
                    return Ok::<i32, sqlx::Error>(pid);
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await??,
    )
}

#[tokio::test]
async fn configured_email_change_uses_portal_sender_fallback() -> TestResult {
    const CHILD: &str = "OTERYN_TEST_EMAIL_CHANGE_SENDER_MODE";
    const TEST: &str =
        "email_change_http::tests::configured_email_change_uses_portal_sender_fallback";
    if let Ok(mode) = std::env::var(CHILD) {
        let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
        let worker = Worker::configured(pool);
        if matches!(mode.as_str(), "missing" | "blank") {
            assert!(worker.is_err());
        } else {
            let worker = worker?.ok_or("email change worker disabled")?;
            assert!(worker.service.ready());
        }
        return Ok(());
    }
    // Configure each child process without mutating the test runner's environment.
    for (mode, smtp_from, mail_from) in [
        ("portal", None, Some("portal@example.invalid")),
        ("override", Some("security@example.invalid"), None),
        ("missing", None, None),
        ("blank", None, Some("portal@example.invalid")),
    ] {
        let mut command = std::process::Command::new(std::env::current_exe()?);
        command
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, mode)
            .env("OTERYN_ACCOUNT_EMAIL_CHANGE", "true")
            .env("OTERYN_PUBLIC_ORIGIN", "https://portal.example.invalid")
            .env("OTERYN_MFA_KEY", "07".repeat(32))
            .env("OTERYN_SMTP_HOST", "smtp.example.invalid")
            .env("OTERYN_SMTP_USERNAME", "fixture")
            .env("OTERYN_SMTP_PASSWORD", "fixture")
            .env_remove("OTERYN_SMTP_FROM")
            .env_remove("OTERYN_MAIL_FROM")
            .env_remove("OTERYN_SMTP_TLS_MODE")
            .env_remove("OTERYN_SMTP_PORT");
        if mode == "blank" {
            command.env("OTERYN_SMTP_USERNAME", " ");
        }
        if let Some(from) = smtp_from {
            command.env("OTERYN_SMTP_FROM", from);
        }
        if let Some(from) = mail_from {
            command.env("OTERYN_MAIL_FROM", from);
        }
        let status = command.status()?;
        assert!(status.success(), "email change sender {mode}: {status}");
    }
    Ok(())
}

#[tokio::test]
async fn postgres_suspended_owner_cancels_confirmed_change() -> TestResult {
    suspended_owner_link("pl", false).await
}

#[tokio::test]
async fn postgres_suspended_owner_reverts_applied_change() -> TestResult {
    suspended_owner_link("en", true).await
}

async fn suspended_owner_link(locale: &str, applied: bool) -> TestResult {
    use oteryn_identity::{export, mfa::Mfa, password};

    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES('old@example.invalid',$1,'active',$2,now()) RETURNING id",
    )
    .bind(password::hash("test-password")?)
    .bind(locale)
    .fetch_one(&db.pool)
    .await?;
    let service = Service {
        pool: db.pool.clone(),
        enabled: true,
        origin: "https://portal.example.invalid".into(),
        security: Arc::new(Authority),
    };
    assert_eq!(
        service
            .request(
                account,
                Request {
                    email: "new@example.invalid".into(),
                    email_confirmation: "new@example.invalid".into(),
                    current_password: "test-password".into(),
                    proof: "verified-test-proof".into(),
                    ..Request::default()
                },
            )
            .await?,
        Outcome::Requested
    );
    let set_status = async |status: &str| -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE accounts SET status=$2,updated_at=now() WHERE id=$1")
            .bind(account)
            .bind(status)
            .execute(&db.pool)
            .await?;
        Ok(())
    };
    let build_service = || Service {
        security: Arc::new(TransactionalSecurity(Mfa::new(db.pool.clone(), [9; 32]))),
        ..service.clone()
    };
    let sender = Arc::new(oteryn_notify::CaptureSender::default());
    let worker = Worker {
        service: build_service(),
        sender: sender.clone(),
    };
    worker.tick().await?;
    assert!(
        sender
            .emails
            .lock()
            .map_err(|_| "mail capture unavailable")?
            .is_empty()
    );
    let web = readiness::advertise(&db.pool, readiness::Role::Web, &service.origin).await?;
    let mismatched = readiness::advertise(
        &db.pool,
        readiness::Role::Worker,
        "https://other.example.invalid",
    )
    .await?;
    worker.tick().await?;
    assert!(
        sender
            .emails
            .lock()
            .map_err(|_| "mail capture unavailable")?
            .is_empty()
    );
    assert!(
        readiness::advertise(&db.pool, readiness::Role::Worker, "invalid")
            .await
            .is_err()
    );
    drop(mismatched);
    let _worker = readiness::advertise(&db.pool, readiness::Role::Worker, &service.origin).await?;
    assert!(readiness::agreed(&db.pool, &service.origin).await?);
    worker.tick().await?;
    drop(web);
    let mailed_path = |recipient: &str| -> Result<String, Box<dyn std::error::Error>> {
        let emails = sender
            .emails
            .lock()
            .map_err(|_| "mail capture unavailable")?;
        let email = emails
            .iter()
            .find(|email| email.recipient == recipient)
            .ok_or("missing email")?;
        let (_, url) = email.text.rsplit_once("\n\n").ok_or("missing email link")?;
        let path = url
            .strip_prefix(&service.origin)
            .ok_or("wrong link origin")?;
        Ok(format!("/{locale}{path}"))
    };
    let confirm = mailed_path("new@example.invalid")?;
    let revert = mailed_path("old@example.invalid")?;
    let build_router = || test_router(build_service(), SessionLayer::new(db.pool.clone()));
    let app = build_router();
    let page = app.clone().oneshot(req("GET", &revert, "", "")?).await?;
    assert_eq!(page.status(), StatusCode::OK);
    let cookie = page.headers()[header::SET_COOKIE]
        .to_str()?
        .split(';')
        .next()
        .ok_or("missing session cookie")?
        .to_owned();
    let html = String::from_utf8(to_bytes(page.into_body(), 100_000).await?.to_vec())?;
    assert!(html.contains(&format!("lang=\"{locale}\"")));
    let csrf = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .and_then(|v| v.split('"').next())
        .ok_or("missing CSRF")?;
    let post = async |app: &Router, path: &str| -> Result<String, Box<dyn std::error::Error>> {
        let response = app
            .clone()
            .oneshot(req("POST", path, &cookie, &format!("_csrf={csrf}"))?)
            .await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        Ok(response.headers()[header::LOCATION].to_str()?.to_owned())
    };
    let flash = async |app: &Router, path: &str| -> Result<String, Box<dyn std::error::Error>> {
        let page = app.clone().oneshot(req("GET", path, &cookie, "")?).await?;
        assert_eq!(page.status(), StatusCode::OK);
        Ok(String::from_utf8(
            to_bytes(page.into_body(), 100_000).await?.to_vec(),
        )?)
    };
    if !applied {
        set_status("suspended").await?;
        assert_eq!(post(&app, &confirm).await?, confirm);
        assert!(
            flash(&app, &confirm)
                .await?
                .contains(&text(locale, "failed")?)
        );
        assert!(
            sqlx::query_scalar::<_, bool>(
                "SELECT confirmed_at IS NULL FROM account_email_changes WHERE account_id=$1",
            )
            .bind(account)
            .fetch_one(&db.pool)
            .await?
        );
        set_status("active").await?;
    }
    assert_eq!(post(&app, &confirm).await?, confirm);
    assert!(
        flash(&app, &confirm)
            .await?
            .contains(&text(locale, "confirmed")?)
    );
    sqlx::query(
        "UPDATE account_email_changes SET apply_after=now()-interval '1 day',
            created_at=now()-interval '8 days' WHERE account_id=$1",
    )
    .bind(account)
    .execute(&db.pool)
    .await?;
    // A delayed change waits until the old-address notice has had its full window.
    sqlx::query(
        "UPDATE account_email_change_mail m SET delivered_at=now()-interval '168 hours'
         FROM account_email_changes c
         WHERE c.id=m.change_id AND c.account_id=$1 AND m.recipient=c.old_email",
    )
    .bind(account)
    .execute(&db.pool)
    .await?;
    if applied {
        assert_eq!(build_service().apply_due().await?, 1);
    }
    set_status("suspended").await?;
    assert_eq!(build_service().apply_due().await?, 0);
    drop(app);
    let app = build_router();
    assert_eq!(
        app.clone()
            .oneshot(req("POST", &revert, &cookie, "")?)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    let wrong_token_path = confirm.replace("/confirm/", "/revert/");
    assert_eq!(post(&app, &wrong_token_path).await?, wrong_token_path);
    assert!(
        flash(&app, &wrong_token_path)
            .await?
            .contains(&text(locale, "failed")?)
    );
    assert_eq!(
        post(&app, &format!("/{locale}/email-change/revert/bad")).await?,
        format!("/{locale}/email-change/revert/invalid")
    );
    let location = post(&app, &revert).await?;
    if applied {
        assert_eq!(location, format!("/{locale}/login"));
    } else {
        assert_eq!(location, revert);
        assert!(
            flash(&app, &revert)
                .await?
                .contains(&text(locale, "cancelled")?)
        );
    }
    assert_eq!(post(&app, &revert).await?, revert);
    assert!(
        flash(&app, &revert)
            .await?
            .contains(&text(locale, "failed")?)
    );
    let stored: (String, String, bool, bool, bool) = sqlx::query_as(
        "SELECT a.email,a.status,c.applied_at IS NOT NULL,c.cancelled_at IS NOT NULL,
                c.reverted_at IS NOT NULL
         FROM accounts a JOIN account_email_changes c ON c.account_id=a.id WHERE a.id=$1",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(
        stored,
        (
            "old@example.invalid".into(),
            "suspended".into(),
            applied,
            !applied,
            applied
        )
    );

    set_status("active").await?;
    assert_eq!(build_service().apply_due().await?, 0);
    let raw = "b".repeat(64);
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,
            idle_expires_at,absolute_expires_at,sudo_until)
         VALUES(sha256($1::bytea),$2,$3,'test',now()+interval '1 hour',
            now()+interval '2 hours',now()+interval '5 minutes')",
    )
    .bind(raw.as_bytes())
    .bind(account)
    .bind("c".repeat(64))
    .execute(&db.pool)
    .await?;
    let body = export::stream_download(&db.pool, &export::ExportConfig { enabled: true }, &raw)
        .await
        .map_err(|status| format!("account export returned {status}"))?;
    let data: serde_json::Value = serde_json::from_slice(&to_bytes(body, 100_000).await?)?;
    assert_eq!(data["account"]["email"], "old@example.invalid");
    let change = &data["account_email_changes"][0];
    assert_eq!(change["cancelled_at"].is_string(), !applied);
    assert_eq!(change["reverted_at"].is_string(), applied);
    db.close().await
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
    let totp = totp_rs::Builder::new()
        .with_secret(totp_rs::Secret::try_from_base32(&enrollment.secret)?)
        .build()?;
    let now = oteryn_db::test_support::unix_seconds_early_in_totp_step().await;
    mfa.confirm(
        account,
        "test-password",
        &totp.generate(now - totp.step()).to_string(),
    )
    .await?
    .ok_or("confirm refused")?;
    let token = session_token.to_string().repeat(64);
    let csrf = if session_token == 'a' { "c" } else { "d" }.repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) SELECT sha256($1::bytea),id,$3,'fixture',now()+interval '1 hour',now()+interval '2 hours',native_security_generation FROM accounts WHERE id=$2")
        .bind(token.as_bytes()).bind(account).bind(&csrf).execute(pool).await?;
    Ok((
        account,
        format!("{}={token}", session::COOKIE_NAME),
        csrf,
        totp.generate(now).to_string(),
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
    let service = Service {
        pool: db.pool.clone(),
        enabled: true,
        origin: "https://portal.example.invalid".into(),
        security: Arc::new(TransactionalSecurity(oteryn_identity::mfa::Mfa::new(
            db.pool.clone(),
            [9; 32],
        ))),
    };
    let app = test_router(service.clone(), SessionLayer::new(db.pool.clone()));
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
    let deadline: String = sqlx::query_scalar("SELECT to_char(expires_at AT TIME ZONE 'UTC','YYYY-MM-DD HH24:MI:SS') FROM account_email_changes WHERE id=$1")
        .bind(change).fetch_one(&db.pool).await?;
    assert!(owner.contains(&format!("Deadline: {deadline} UTC")));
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
               applied_at=now()-interval '31 days',previous_backup_email='historical@example.invalid',
               previous_backup_verified_at=now()-interval '32 days' WHERE id=$1 RETURNING *)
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
    let service = Service {
        pool: db.pool.clone(),
        enabled: true,
        origin: "https://portal.example.invalid".into(),
        security: Arc::new(TransactionalSecurity(oteryn_identity::mfa::Mfa::new(
            db.pool.clone(),
            [9; 32],
        ))),
    };
    let app = test_router(service.clone(), SessionLayer::new(db.pool.clone()));
    let page = "/pl/account/security/email";
    let path = "/pl/account/security/email/manage";
    let response = app.clone().oneshot(req("GET", page, &cookie, "")?).await?;
    let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
    assert!(html.contains("v•••@example.invalid"));
    assert!(!html.contains("verified@example.invalid"));
    assert!(html.contains("Usuń zapasowy adres e-mail"));
    let version: String = sqlx::query_scalar(
        "SELECT extract(epoch FROM verified_at)::text FROM account_backup_emails WHERE account_id=$1",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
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
    assert!(!html.contains("v•••@example.invalid"));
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
                (SELECT count(*) FROM account_email_changes WHERE account_id=$1 AND previous_backup_email IS NOT NULL),
                (SELECT count(*) FROM audit_log WHERE actor=$1 AND action='identity.backup_email_removed')",
    ).bind(account).fetch_one(&db.pool).await?;
    assert_eq!((backup, history, audit), (0, 0, 1));
    db.close().await
}

#[tokio::test]
async fn postgres_localized_legacy_email_recovery_renews_and_confirms() -> TestResult {
    let mut db = database::Database::before_email_retry().await?;
    let key = "test-legacy-key";
    let digest = oteryn_identity::password::hash(&oteryn_identity::recovery_key::normalize(key))?;
    let cases = [
        ("pl", "old-pl@example.invalid", "new-pl@example.invalid"),
        ("en", "old-en@example.invalid", "new-en@example.invalid"),
    ];
    for (locale, old, new) in cases {
        let (account, _) = database::legacy_recovery(&db.pool, old, new, locale, &digest).await?;
        if locale == "pl" {
            sqlx::query(
                "INSERT INTO account_roles(account_id,role_id)
                 SELECT $1,id FROM roles WHERE key='platform_admin'",
            )
            .bind(account)
            .execute(&db.pool)
            .await?;
        }
    }
    sqlx::query(
        "UPDATE account_email_changes SET expires_at=clock_timestamp()-interval '1 second'",
    )
    .execute(&db.pool)
    .await?;
    oteryn_db::migrate(&db.pool).await?;
    db.restart_pool().await?;
    // Both roles advertise the mail origin, as a ready deployment does.
    let presence = db.advertise_email_change().await?;
    let service = Service {
        pool: db.pool.clone(),
        enabled: true,
        origin: "https://portal.example.invalid".into(),
        security: Arc::new(TransactionalSecurity(oteryn_identity::mfa::Mfa::new(
            db.pool.clone(),
            [9; 32],
        ))),
    };
    let sessions = SessionLayer::new(db.pool.clone());
    let mut disabled = service.clone();
    disabled.enabled = false;
    let disabled = test_router(disabled, sessions.clone());
    let app = test_router(service, sessions);
    for (locale, old, new) in cases {
        let path = format!("/{locale}/email-change/recover");
        for method in ["GET", "POST"] {
            let response = disabled
                .clone()
                .oneshot(req(method, &path, "", "")?)
                .await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }
        let page = app.clone().oneshot(req("GET", &path, "", "")?).await?;
        assert_eq!(page.status(), StatusCode::OK);
        let cookie = page.headers()[header::SET_COOKIE]
            .to_str()?
            .split(';')
            .next()
            .ok_or("missing session cookie")?
            .to_owned();
        let html = String::from_utf8(to_bytes(page.into_body(), 100_000).await?.to_vec())?;
        assert!(html.contains(&format!("lang=\"{locale}\"")));
        let csrf = html
            .split("name=\"_csrf\" value=\"")
            .nth(1)
            .and_then(|value| value.split('"').next())
            .ok_or("missing CSRF")?;
        let form = format!("current_email={old}&email={new}&email_confirmation={new}");
        let no_csrf = app
            .clone()
            .oneshot(req("POST", &path, &cookie, &format!("{form}&proof={key}"))?)
            .await?;
        assert_eq!(no_csrf.status(), StatusCode::FORBIDDEN);
        let submit = |proof| {
            req(
                "POST",
                &path,
                &cookie,
                &format!("{form}&_csrf={csrf}&proof={proof}"),
            )
        };
        let bad = app.clone().oneshot(submit("wrong-key")?).await?;
        assert_eq!(bad.status(), StatusCode::FOUND);
        let pending: i64 =
            sqlx::query_scalar("SELECT count(*) FROM account_email_changes WHERE old_email=$1")
                .bind(old)
                .fetch_one(&db.pool)
                .await?;
        assert_eq!(pending, 1);

        let response = app.clone().oneshot(submit(key)?).await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(response.headers()[header::LOCATION], path);
        let mail: String = sqlx::query_scalar(
            "SELECT m.body FROM account_email_change_mail m JOIN account_email_changes c ON c.id=m.change_id
             WHERE c.old_email=$1 AND c.cancelled_at IS NULL AND m.recipient=$2",
        ).bind(old).bind(new).fetch_one(&db.pool).await?;
        let token = mail
            .rsplit('/')
            .next()
            .filter(|token| valid_token(token))
            .ok_or("missing renewed confirmation token")?;
        let response = app
            .clone()
            .oneshot(req(
                "POST",
                &format!("/{locale}/email-change/confirm/{token}"),
                &cookie,
                &format!("_csrf={csrf}"),
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(
            response.headers()[header::LOCATION],
            format!("/{locale}/login")
        );
        let installed: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT FROM accounts a JOIN account_email_changes c ON c.account_id=a.id
             WHERE c.old_email=$1 AND c.applied_at IS NOT NULL AND a.email=$2)",
        ).bind(old).bind(new).fetch_one(&db.pool).await?;
        assert!(installed);
    }
    drop(presence);
    db.close().await
}

async fn charged(pool: &PgPool, policy: &str) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar("SELECT max(count)::bigint FROM web_rate_limits WHERE limiter_name=$1")
        .bind(policy)
        .fetch_one(pool)
        .await
}

/// The waiting connections close when an attempt is counted. Its proof is still
/// checked, and it is counted once.
#[tokio::test]
async fn postgres_closed_connection_does_not_lose_a_counted_email_recovery() -> TestResult {
    use oteryn_db::test_support::{
        ConnectionLoss, connections_lost, lose_connections, untested_pool,
    };
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = database::Database::open_ready().await? else {
        return Ok(());
    };
    let account = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,'old@example.invalid',$2,'active','en',now())").bind(account).bind(oteryn_identity::password::hash("test-password")?).execute(&db.pool).await?;
    let mut keys = oteryn_identity::recovery_key::RecoveryKeys::new(db.pool.clone());
    keys.enabled = oteryn_identity::recovery_key::Enabled(true);
    let key = keys.generate(account, "test-password").await?;
    keys.confirm(account, "test-password", &key).await?;
    let pool = untested_pool(&db.pool).await?;
    let service = Service {
        pool: pool.clone(),
        enabled: true,
        origin: "https://portal.example.invalid".into(),
        security: Arc::new(TransactionalSecurity(oteryn_identity::mfa::Mfa::new(
            pool.clone(),
            [9; 32],
        ))),
    };
    let app = test_router(service, SessionLayer::new(pool.clone()));
    let path = "/en/email-change/recover";
    let response = app.clone().oneshot(req("GET", path, "", "")?).await?;
    let cookie = response.headers()[header::SET_COOKIE]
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
    let form = serde_urlencoded::to_string([
        ("_csrf", csrf),
        ("current_email", "old@example.invalid"),
        ("email", "new@example.invalid"),
        ("email_confirmation", "new@example.invalid"),
        ("proof", key.as_str()),
    ])?;
    // The source-wide budget is charged first and the address second.
    lose_connections(
        &pool,
        ConnectionLoss::Waiting,
        2,
        "AFTER INSERT OR UPDATE ON web_rate_limits FOR EACH ROW
         WHEN (NEW.limiter_name='identity-recovery-key-use')",
    )
    .await?;
    let response = app
        .clone()
        .oneshot(req("POST", path, &cookie, &form)?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert!(connections_lost(&pool, 2).await?);
    assert_eq!(
        charged(&db.pool, "identity-recovery-key-use").await?,
        Some(1)
    );
    let mail: String = sqlx::query_scalar(
        "SELECT body FROM account_email_change_mail WHERE recipient='new@example.invalid'",
    )
    .fetch_one(&db.pool)
    .await?;
    let token = mail.rsplit('/').next().ok_or("missing token")?;

    lose_connections(
        &pool,
        ConnectionLoss::Waiting,
        1,
        "AFTER INSERT OR UPDATE ON web_rate_limits FOR EACH ROW
         WHEN (NEW.limiter_name='identity-email-token')",
    )
    .await?;
    let response = app
        .oneshot(req(
            "POST",
            &format!("/en/email-change/confirm/{token}"),
            &cookie,
            &format!("_csrf={csrf}"),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert!(connections_lost(&pool, 1).await?);
    assert_eq!(charged(&db.pool, "identity-email-token").await?, Some(1));
    let email: String = sqlx::query_scalar("SELECT email FROM accounts WHERE id=$1")
        .bind(account)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(email, "new@example.invalid");
    pool.close().await;
    db.close().await
}

#[tokio::test]
async fn postgres_closed_connection_does_not_lose_a_counted_email_cancellation() -> TestResult {
    use oteryn_db::test_support::{
        ConnectionLoss, connections_lost, lose_connections, untested_pool,
    };
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = database::Database::open_ready().await? else {
        return Ok(());
    };
    let (account, cookie, csrf, proof) =
        email_owner(&db.pool, "owner@example.invalid", 'a').await?;
    let (change, _) = legacy_pending(
        &db.pool,
        account,
        "owner@example.invalid",
        "blocked@example.invalid",
        "primary",
    )
    .await?;
    let pool = untested_pool(&db.pool).await?;
    let service = Service {
        pool: pool.clone(),
        enabled: true,
        origin: "https://portal.example.invalid".into(),
        security: Arc::new(TransactionalSecurity(oteryn_identity::mfa::Mfa::new(
            pool.clone(),
            [9; 32],
        ))),
    };
    let app = test_router(service, SessionLayer::new(pool.clone()));
    lose_connections(
        &pool,
        ConnectionLoss::Waiting,
        1,
        "AFTER INSERT OR UPDATE ON web_rate_limits FOR EACH ROW
         WHEN (NEW.limiter_name='identity-email-change')",
    )
    .await?;
    let response = app
        .oneshot(req(
            "POST",
            "/en/account/security/email/manage",
            &cookie,
            &owner_action(&csrf, "cancel", &change.to_string(), &proof)?,
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert!(connections_lost(&pool, 1).await?);
    assert_eq!(charged(&db.pool, "identity-email-change").await?, Some(1));
    let cancelled: bool = sqlx::query_scalar(
        "SELECT cancelled_at IS NOT NULL FROM account_email_changes WHERE id=$1",
    )
    .bind(change)
    .fetch_one(&db.pool)
    .await?;
    assert!(cancelled);
    pool.close().await;
    db.close().await
}

#[test]
fn backup_address_masks_short_and_multibyte_names() {
    assert_eq!(masked_address("x@example.org"), "•••@example.org");
    assert_eq!(masked_address("żaba@example.org"), "ż•••@example.org");
    assert_eq!(masked_address("invalid"), "•••");
}
