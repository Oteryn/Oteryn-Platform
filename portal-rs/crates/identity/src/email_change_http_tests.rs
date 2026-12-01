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

#[tokio::test]
async fn postgres_player_email_posts_require_worker_origin() -> TestResult {
    const CHILD: &str = "OTERYN_TEST_PLAYER_EMAIL_WORKER";
    const PUBLIC: &str = "https://portal.example.invalid";
    const LOOPBACK: &str = "https://127.0.0.1:8443";
    let mode = match std::env::var(CHILD) {
        Ok(mode) => mode,
        Err(_) => {
            for (mode, worker, flag) in [
                ("split", LOOPBACK, "true"),
                ("shared", PUBLIC, "true"),
                ("off", LOOPBACK, "false"),
            ] {
                let output = std::process::Command::new(std::env::current_exe()?)
                    .args(["--exact", "email_change_http::tests::postgres_player_email_posts_require_worker_origin", "--nocapture"])
                    .env(CHILD, mode)
                    .env("OTERYN_ACCOUNT_EMAIL_CHANGE", flag)
                    .env("OTERYN_PUBLIC_ORIGIN", PUBLIC)
                    .env("OTERYN_ADMIN_ACCOUNT_EMAIL_WORKER_ORIGIN", worker)
                    .env("OTERYN_ADMIN_ACCOUNT_SECURITY_EDITS_ENABLED", "false")
                    .env("OTERYN_MFA_KEY", "19".repeat(32))
                    .env("OTERYN_SMTP_HOST", "smtp.example.invalid")
                    .env("OTERYN_SMTP_USERNAME", "fixture")
                    .env("OTERYN_SMTP_PASSWORD", "fixture")
                    .env("OTERYN_SMTP_FROM", "sender@example.invalid")
                    .env("OTERYN_SMTP_TLS_MODE", "starttls")
                    .env("OTERYN_SMTP_PORT", "587")
                    .output()?;
                assert!(
                    output.status.success(),
                    "{mode}: {}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            return Ok(());
        }
    };
    if mode == "off" {
        let app = configured_router(oteryn_db::lazy_pool(
            "postgres://portal@127.0.0.1:1/unreachable",
        )?);
        assert!(!app.has_routes());
        for locale in ["pl", "en"] {
            assert!(
                oteryn_identity::navigation::overview_actions(locale, false, false)
                    .iter()
                    .all(|link| link.section != "account-email-change")
            );
            for route in ["account/security/email", "email-change/recover"] {
                for method in ["GET", "POST"] {
                    let path = format!("/{locale}/{route}");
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
    let password_hash = oteryn_identity::password::hash("test-password")?;
    let recovery_proof = "abcdef123456";
    let recovery_hash =
        oteryn_identity::password::hash(&oteryn_identity::recovery_key::normalize(recovery_proof))?;
    let mfa = oteryn_identity::mfa::Mfa::configured(db.pool.clone())?;
    let secret = [3; 20];
    let totp = totp_rs::TOTP::new(totp_rs::Algorithm::SHA1, 6, 1, 30, secret.to_vec())?;

    for locale in ["pl", "en"] {
        for flow in ["primary", "backup", "assisted", "recovery"] {
            let old = format!("{locale}-{flow}@example.invalid");
            let new = format!("{locale}-{flow}-new@example.invalid");
            let id: Uuid = sqlx::query_scalar(
                "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
                 VALUES($1,$2,'active',$3,now()) RETURNING id",
            )
            .bind(&old)
            .bind(&password_hash)
            .bind(locale)
            .fetch_one(&db.pool)
            .await?;
            let recovery = flow == "recovery";
            let assisted = flow == "assisted";
            if assisted {
                sqlx::query(
                    "INSERT INTO account_email_changes(account_id,kind,old_email,new_email,
                         confirmation_hash,revert_hash,immediate,apply_after,expires_at,revert_until,initiated_by_staff)
                     VALUES($1,'primary',$2,$3,sha256(convert_to($2,'UTF8')),sha256(convert_to($3,'UTF8')),
                         false,now()+interval '7 days',now()+interval '8 days',now()+interval '30 days',true)",
                ).bind(id).bind(&old).bind(&new).execute(&db.pool).await?;
            }
            let proof = if recovery {
                sqlx::query(
                    "INSERT INTO account_recovery_keys(account_id,key_hash,confirmed_at)
                     VALUES($1,$2,now())",
                )
                .bind(id)
                .bind(&recovery_hash)
                .execute(&db.pool)
                .await?;
                recovery_proof.to_owned()
            } else {
                assert!(
                    mfa.enroll_with_secret(id, "test-password", secret)
                        .await?
                        .is_some()
                );
                sqlx::query("UPDATE account_mfa_totp SET confirmed=true WHERE account_id=$1")
                    .bind(id)
                    .execute(&db.pool)
                    .await?;
                totp.generate_current()?
            };
            let csrf = "c".repeat(64);
            let signed_in = format!("{:x}", sha2::Sha256::digest(old.as_bytes()));
            let guest = format!("{:x}", sha2::Sha256::digest(new.as_bytes()));
            for (raw, account) in [(&signed_in, Some(id)), (&guest, None)] {
                sqlx::query(
                    "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at)
                     VALUES(sha256($1::bytea),$2,$3,'worker origin test',now()+interval '1 hour',now()+interval '1 day')",
                ).bind(raw.as_bytes()).bind(account).bind(&csrf).execute(&db.pool).await?;
            }
            let (route, raw) = if recovery {
                ("email-change/recover", guest)
            } else {
                ("account/security/email", signed_in)
            };
            let path = format!("/{locale}/{route}");
            let cookie = format!("{}={raw}", session::COOKIE_NAME);
            let peer = ConnectInfo(SocketAddr::from((
                [192, 0, 2, if locale == "pl" { 44 } else { 45 }],
                1234,
            )));
            let post = |csrf: &str, proof: &str| -> Result<_, Box<dyn std::error::Error>> {
                let mut request = req(
                    "POST",
                    &path,
                    &cookie,
                    &format!(
                        "_csrf={csrf}&current_email={old}&email={new}&email_confirmation={new}&current_password=test-password&proof={proof}{}",
                        if flow == "backup" { "&backup=true" } else { "" }
                    ),
                )?;
                request.extensions_mut().insert(peer);
                request
                    .headers_mut()
                    .insert(header::ORIGIN, header::HeaderValue::from_static(PUBLIC));
                Ok(request)
            };
            let state = || {
                sqlx::query_as::<_, (i64, i64, i64, bool, bool)>(
                "SELECT
                    (SELECT count(*) FROM account_email_changes WHERE account_id=$1 AND cancelled_at IS NULL),
                    (SELECT count(*) FROM account_email_changes WHERE account_id=$1 AND owner_approved_at IS NOT NULL),
                    (SELECT count(*) FROM account_email_change_mail m
                        JOIN account_email_changes c ON c.id=m.change_id WHERE c.account_id=$1),
                    EXISTS(SELECT FROM web_sessions WHERE account_id=$1),
                    EXISTS(SELECT FROM account_recovery_keys WHERE account_id=$1 AND used_at IS NOT NULL)
                    OR EXISTS(SELECT FROM account_mfa_totp WHERE account_id=$1 AND last_step>=0)",
            ).bind(id).fetch_one(&db.pool)
            };
            let before = (i64::from(assisted), 0, 0, true, false);
            assert_eq!(
                app.clone().oneshot(post("", &proof)?).await?.status(),
                StatusCode::FORBIDDEN
            );
            if mode == "shared" {
                assert_eq!(
                    app.clone()
                        .oneshot(post(&csrf, "bad-proof")?)
                        .await?
                        .status(),
                    StatusCode::FOUND
                );
                assert_eq!(state().await?, before, "{locale} {flow} bad proof");
            }
            let response = app.clone().oneshot(post(&csrf, &proof)?).await?;
            if mode == "split" {
                assert_eq!(
                    response.status(),
                    StatusCode::SERVICE_UNAVAILABLE,
                    "{locale} {flow}"
                );
                assert_eq!(state().await?, before, "{locale} {flow}");
            } else {
                assert_eq!(response.status(), StatusCode::FOUND, "{locale} {flow}");
                let committed = (1, i64::from(assisted), 2, !recovery, true);
                assert_eq!(state().await?, committed, "{locale} {flow}");
                assert_eq!(
                    app.clone().oneshot(post(&csrf, &proof)?).await?.status(),
                    StatusCode::FOUND
                );
                assert_eq!(state().await?, committed, "{locale} {flow} replay");
            }
        }
    }
    if mode == "shared" {
        let mut worker = Worker::configured(db.pool.clone())?.ok_or("worker disabled")?;
        let sender = Arc::new(oteryn_notify::CaptureSender::default());
        worker.sender = sender.clone();
        // A worker started with the staging loopback origin must preserve queued links.
        worker.service.origin = LOOPBACK.into();
        worker.tick().await?;
        assert!(
            sender
                .emails
                .lock()
                .map_err(|_| "capture poisoned")?
                .is_empty()
        );
        assert_eq!(
            sqlx::query(
                "UPDATE account_email_change_mail SET next_attempt_at=now()
                         WHERE delivered_at IS NULL AND delivery_attempts=1 AND body<>''"
            )
            .execute(&db.pool)
            .await?
            .rows_affected(),
            16
        );
        // Restart with the shared origin and retry the preserved rows.
        let mut restarted = Worker::configured(db.pool.clone())?.ok_or("worker disabled")?;
        restarted.sender = sender.clone();
        restarted.tick().await?;
        restarted.tick().await?;
        let delivered: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM account_email_change_mail WHERE delivered_at IS NOT NULL AND body=''",
        ).fetch_one(&db.pool).await?;
        assert_eq!(delivered, 16);
        let emails = sender.emails.lock().map_err(|_| "capture poisoned")?;
        assert_eq!(emails.len(), 16);
        for email in emails.iter() {
            let locale = email.recipient.split('-').next().ok_or("missing locale")?;
            assert_eq!(email.subject, super::text(locale, "title")?);
            let (_, link) = email.text.rsplit_once("\n\n").ok_or("missing link")?;
            assert!(link.starts_with(&format!("{PUBLIC}/email-change/")));
        }
    }
    db.close().await
}
