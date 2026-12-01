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
    const CHILD: &str = "OTERYN_TEST_EMAIL_CHANGE_DISABLED_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "email_change_http::tests::disabled_routes_are_absent",
            ])
            .env(CHILD, "1")
            .env("OTERYN_ACCOUNT_EMAIL_CHANGE", "false")
            .env("OTERYN_PUBLIC_ORIGIN", "https://portal.example.invalid")
            .env("OTERYN_MFA_KEY", "19".repeat(32))
            .status()?;
        assert!(status.success());
        return Ok(());
    }
    let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
    assert!(Worker::configured(pool.clone())?.is_none());
    let app = configured_router(pool);
    for prefix in ["", "/pl", "/en"] {
        for path in [
            "/account/security/email",
            "/email-change/recover",
            "/email-change/confirm/token",
            "/email-change/revert/token",
        ] {
            let path = format!("{prefix}{path}");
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
    let mut registry = oteryn_ui::Registry::default();
    oteryn_identity::navigation::register(&mut registry);
    for locale in ["pl", "en"] {
        let chrome = registry.chrome(
            locale,
            "/account",
            oteryn_ui::Account::SignedIn {
                csrf: String::new(),
                passkeys_eligible: true,
            },
        );
        assert!(
            chrome
                .entries
                .iter()
                .any(|link| link.section == "account-notifications")
        );
        assert!(
            !chrome
                .entries
                .iter()
                .any(|link| link.section == "account-email-change")
        );
        let links = oteryn_identity::navigation::overview_actions(locale, true, false);
        assert!(
            !links
                .iter()
                .any(|link| link.section == "account-email-change")
        );
    }
    assert!(
        registry
            .panels
            .visible(oteryn_ui::panels::Panel::Player, |_| true)
            .all(|entry| entry.route != "account/security/email")
    );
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
    let build_router = || router(build_service(), SessionLayer::new(db.pool.clone()), false);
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
