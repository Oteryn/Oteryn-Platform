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

#[derive(Debug, Default)]
struct StaffNoticeDelivery(std::sync::Mutex<Vec<(String, String)>>);

impl oteryn_notify::EmailSender for StaffNoticeDelivery {
    fn send<'a>(&'a self, email: &'a oteryn_notify::Email) -> oteryn_notify::NotifyFuture<'a, ()> {
        Box::pin(async move {
            if let Ok(mut delivered) = self.0.lock() {
                delivered.push((email.recipient.clone(), email.text.clone()));
            }
            Ok(())
        })
    }
}

impl StaffNoticeDelivery {
    fn path(&self, recipient: &str, prefix: &str, origin: &str) -> Option<String> {
        self.0.lock().ok()?.iter().find_map(|(to, body)| {
            let (_, link) = body.rsplit_once("\n\n")?;
            let path = link.strip_prefix(origin)?;
            (to == recipient && path.starts_with(prefix)).then(|| path.to_owned())
        })
    }
}

#[tokio::test]
async fn postgres_rollback_staff_notice_approval_keeps_wait_and_role_guard() -> TestResult {
    use oteryn_identity::{mfa::Mfa, password};

    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL is required")?;
    sqlx::raw_sql(include_str!(
        "../tests/fixtures/retained_staff_email_change.sql"
    ))
    .execute(&db.pool)
    .await?;
    let origin = "https://portal.example.invalid";
    let service = Service {
        pool: db.pool.clone(),
        enabled: true,
        origin: origin.into(),
        security: Arc::new(TransactionalSecurity(Mfa::new(db.pool.clone(), [7; 32]))),
    };
    let sender = Arc::new(StaffNoticeDelivery::default());
    let worker = || Worker {
        service: service.clone(),
        sender: sender.clone(),
    };
    let app = || router(service.clone(), SessionLayer::new(db.pool.clone()), true);

    let password_hash = password::hash("test-password")?;
    let proof = "abcdef123456";
    let key_hash = password::hash(&oteryn_identity::recovery_key::normalize(proof))?;
    for (locale, session_token) in [("en", "a".repeat(64)), ("pl", "b".repeat(64))] {
        let old = format!("old-{locale}@example.invalid");
        let new = format!("new-{locale}@example.invalid");
        let account: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
             VALUES($1,$2,'active',$3,now()) RETURNING id",
        )
        .bind(&old)
        .bind(&password_hash)
        .bind(locale)
        .fetch_one(&db.pool)
        .await?;
        sqlx::query("INSERT INTO account_recovery_keys(account_id,key_hash,confirmed_at) VALUES($1,$2,now())")
            .bind(account).bind(&key_hash).execute(&db.pool).await?;
        let csrf = "c".repeat(64);
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at)
             VALUES(sha256($1::bytea),$2,$3,'staff notice test',now()+interval '1 hour',now()+interval '1 day')",
        )
        .bind(session_token.as_bytes()).bind(account).bind(&csrf).execute(&db.pool).await?;
        let cookie = format!("{}={session_token}", session::COOKIE_NAME);
        let proposal: Uuid = sqlx::query_scalar(
            "INSERT INTO account_email_changes(account_id,kind,old_email,new_email,
                confirmation_hash,revert_hash,immediate,created_at,apply_after,expires_at,revert_until,
                initiated_by_staff)
             VALUES($1,'primary',$2,$3,sha256($2::text::bytea),sha256($3::text::bytea),false,
                now()-interval '7 days',now(),now()+interval '1 day',now()+interval '23 days',true)
             RETURNING id",
        )
        .bind(account).bind(&old).bind(&new).fetch_one(&db.pool).await?;
        let settings = format!("/{locale}/account/security/email");
        sqlx::query("INSERT INTO account_email_change_mail(change_id,recipient,subject,body) VALUES($1,$2,$3,$4)")
            .bind(proposal)
            .bind(&old)
            .bind(text(locale, "title")?)
            .bind(format!("{new}\n\n{origin}{settings}"))
            .execute(&db.pool)
            .await?;
        let disabled = Service {
            enabled: false,
            ..service.clone()
        };
        assert!(
            Worker {
                service: disabled.clone(),
                sender: sender.clone()
            }
            .tick()
            .await
            .is_err()
        );
        assert!(sender.path(&old, &settings, origin).is_none());
        let off = router(disabled, SessionLayer::new(db.pool.clone()), true);
        for method in ["GET", "POST"] {
            assert_eq!(
                off.clone()
                    .oneshot(req(method, &settings, &cookie, "")?)
                    .await?
                    .status(),
                StatusCode::NOT_FOUND
            );
        }

        worker().tick().await?;
        let settings = sender
            .path(&old, &settings, origin)
            .ok_or("staff notice was not delivered")?;
        let browser = app();
        let page = browser
            .clone()
            .oneshot(req("GET", &settings, &cookie, "")?)
            .await?;
        assert_eq!(page.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(page.into_body(), 100_000).await?.to_vec())?;
        assert!(html.contains(&format!("lang=\"{locale}\"")));
        assert!(html.contains(&text(locale, "title")?));
        let form = |password: &str, key: &str| {
            format!(
                "email={new}&email_confirmation={new}&current_password={password}&recovery=true&proof={key}"
            )
        };
        let submit = |password, key| {
            req(
                "POST",
                &settings,
                &cookie,
                &format!("_csrf={csrf}&{}", form(password, key)),
            )
        };
        assert_eq!(
            browser
                .clone()
                .oneshot(req(
                    "POST",
                    &settings,
                    &cookie,
                    &form("test-password", proof)
                )?)
                .await?
                .status(),
            StatusCode::FORBIDDEN,
        );
        for (password, key) in [("incorrect", proof), ("test-password", "incorrect")] {
            let response = browser.clone().oneshot(submit(password, key)?).await?;
            assert_eq!(response.status(), StatusCode::FOUND);
            assert_eq!(response.headers()[header::LOCATION], settings);
        }
        assert!(sqlx::query_scalar::<_, bool>(
            "SELECT c.cancelled_at IS NULL AND c.owner_approved_at IS NULL AND k.used_at IS NULL
             FROM account_email_changes c JOIN account_recovery_keys k USING(account_id) WHERE c.id=$1"
        ).bind(proposal).fetch_one(&db.pool).await?);

        let response = browser.oneshot(submit("test-password", proof)?).await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(
            response.headers()[header::LOCATION],
            format!("/{locale}/email-change/recover")
        );
        let (id, assisted, delayed, key_used, signed_out): (Uuid, bool, bool, bool, bool) =
            sqlx::query_as(
                "SELECT c.id,c.initiated_by_staff AND c.owner_approved_at IS NOT NULL,
                    NOT c.immediate AND c.apply_after=c.owner_approved_at+interval '7 days',
                    k.used_at IS NOT NULL,
                    NOT EXISTS (SELECT FROM web_sessions s WHERE s.account_id=c.account_id)
             FROM account_email_changes c JOIN account_recovery_keys k USING(account_id)
             WHERE c.account_id=$1 AND c.cancelled_at IS NULL",
            )
            .bind(account)
            .fetch_one(&db.pool)
            .await?;
        assert!(
            assisted && delayed,
            "{locale}: approval lost staff provenance or the seven-day wait"
        );
        assert!(key_used && signed_out);

        // Recreate the worker and router after approval. Only persisted state crosses this boundary.
        worker().tick().await?;
        let confirmation = sender
            .path(&new, "/email-change/confirm/", origin)
            .ok_or("missing confirmation mail")?;
        let revert = sender
            .path(&old, "/email-change/revert/", origin)
            .ok_or("missing revert mail")?;
        let browser = app();
        let page = browser
            .clone()
            .oneshot(req("GET", &confirmation, "", "")?)
            .await?;
        assert_eq!(page.status(), StatusCode::OK);
        let guest_cookie = page.headers()[header::SET_COOKIE]
            .to_str()?
            .split(';')
            .next()
            .ok_or("missing cookie")?
            .to_owned();
        let html = String::from_utf8(to_bytes(page.into_body(), 100_000).await?.to_vec())?;
        let guest_csrf = html
            .split("name=\"_csrf\" value=\"")
            .nth(1)
            .and_then(|v| v.split('"').next())
            .ok_or("missing CSRF")?;
        let guest_form = format!("_csrf={guest_csrf}");
        for expected in ["confirmed", "failed"] {
            let response = browser
                .clone()
                .oneshot(req("POST", &confirmation, &guest_cookie, &guest_form)?)
                .await?;
            assert_eq!(response.status(), StatusCode::FOUND);
            let location = response.headers()[header::LOCATION].to_str()?;
            let language = location.split('/').nth(1).ok_or("missing language")?;
            let page = browser
                .clone()
                .oneshot(req("GET", location, &guest_cookie, "")?)
                .await?;
            let html = String::from_utf8(to_bytes(page.into_body(), 100_000).await?.to_vec())?;
            assert!(html.contains(&text(language, expected)?));
        }
        worker().tick().await?;
        assert!(
            sqlx::query_scalar::<_, bool>(
                "SELECT a.email=c.old_email AND c.confirmed_at IS NOT NULL AND c.applied_at IS NULL
             FROM account_email_changes c JOIN accounts a ON a.id=c.account_id WHERE c.id=$1"
            )
            .bind(id)
            .fetch_one(&db.pool)
            .await?
        );

        let grant = || {
            sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'").bind(account)
        };
        let mut promotion = db.pool.begin().await?;
        assert_eq!(grant().execute(&mut *promotion).await?.rows_affected(), 1);
        assert!(
            sqlx::query_scalar::<_, bool>(
                "SELECT cancelled_at IS NOT NULL FROM account_email_changes WHERE id=$1"
            )
            .bind(id)
            .fetch_one(&mut *promotion)
            .await?
        );
        promotion.rollback().await?;

        // Move the persisted request window forward to exercise the due job without sleeping.
        sqlx::query("UPDATE account_email_changes SET apply_after=clock_timestamp() WHERE id=$1")
            .bind(id)
            .execute(&db.pool)
            .await?;
        worker().tick().await?;
        let applied_at = || {
            sqlx::query_scalar::<_, sqlx::types::time::OffsetDateTime>(
                "SELECT applied_at FROM account_email_changes WHERE id=$1",
            )
            .bind(id)
            .fetch_one(&db.pool)
        };
        let installed = applied_at().await?;
        worker().tick().await?;
        assert_eq!(applied_at().await?, installed);
        assert!(
            sqlx::query_scalar::<_, bool>(
                "SELECT a.email=c.new_email AND a.email_verified_at=c.applied_at
                    AND c.initiated_by_staff AND c.owner_approved_at IS NOT NULL
             FROM account_email_changes c JOIN accounts a ON a.id=c.account_id WHERE c.id=$1"
            )
            .bind(id)
            .fetch_one(&db.pool)
            .await?
        );

        let Err(blocked) = grant().execute(&db.pool).await else {
            return Err("promotion must wait while the assisted change is reversible".into());
        };
        assert_eq!(
            blocked
                .as_database_error()
                .and_then(sqlx::error::DatabaseError::constraint),
            Some("role_grant_assisted_email_reversible")
        );

        sqlx::query(
            "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,sudo_until)
             VALUES(sha256($1::bytea),$2,$3,'owner export',now()+interval '1 hour',now()+interval '1 day',now()+interval '5 minutes')",
        )
        .bind(session_token.as_bytes()).bind(account).bind(&csrf).execute(&db.pool).await?;
        let export = oteryn_identity::export::stream_download(
            &db.pool,
            &oteryn_identity::export::ExportConfig { enabled: true },
            &session_token,
        )
        .await
        .map_err(|status| format!("owner export returned {status}"))?;
        let exported: serde_json::Value =
            serde_json::from_slice(&to_bytes(export, 100_000).await?)?;
        assert_eq!(exported["account"]["email"], new);
        let history = exported["account_email_changes"]
            .as_array()
            .ok_or("missing email change history")?;
        let approved = history
            .iter()
            .find(|row| row["id"] == id.to_string())
            .ok_or("missing approved change")?;
        assert_eq!(approved["immediate"], false);
        assert!(approved["applied_at"].is_string());

        let response = browser
            .oneshot(req("POST", &revert, &guest_cookie, &guest_form)?)
            .await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert!(
            sqlx::query_scalar::<_, bool>(
                "SELECT a.email=c.old_email AND c.reverted_at IS NOT NULL
             FROM account_email_changes c JOIN accounts a ON a.id=c.account_id WHERE c.id=$1"
            )
            .bind(id)
            .fetch_one(&db.pool)
            .await?
        );
        assert_eq!(grant().execute(&db.pool).await?.rows_affected(), 1);
    }
    db.close().await
}
