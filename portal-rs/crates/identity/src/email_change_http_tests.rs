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
    for lang in ["en", "pl"] {
        if std::env::var("OTERYN_ACCOUNT_EMAIL_CHANGE").as_deref() != Ok("true") {
            let mut registry = oteryn_ui::Registry::default();
            oteryn_identity::navigation::register(&mut registry);
            let entries = registry
                .chrome(
                    lang,
                    "/account",
                    oteryn_ui::Account::SignedIn {
                        csrf: String::new(),
                        passkeys_eligible: false,
                    },
                )
                .entries;
            assert!(
                entries
                    .iter()
                    .any(|entry| entry.url.ends_with("/account/notifications"))
            );
            assert!(
                !entries
                    .iter()
                    .any(|entry| entry.url.ends_with("/account/security/email"))
            );
            assert!(
                !oteryn_identity::navigation::overview_actions(lang, false, false)
                    .iter()
                    .any(|entry| entry.url.ends_with("/account/security/email"))
            );
        }
        for route in ["account/security/email", "email-change/recover"] {
            for method in ["GET", "POST"] {
                assert_eq!(
                    app.clone()
                        .oneshot(req(method, &format!("/{lang}/{route}"), "", "")?)
                        .await?
                        .status(),
                    StatusCode::NOT_FOUND
                );
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn postgres_rollback_staff_notice_retains_owner_approval_and_seven_day_wait() -> TestResult {
    use oteryn_identity::{export, mfa::Mfa, password, recovery_key};

    type Delivery = (Uuid, String, String);
    #[derive(Debug, Default)]
    struct Mailbox(std::sync::Mutex<Vec<Delivery>>);
    impl Mailbox {
        fn deliveries(&self) -> Result<std::sync::MutexGuard<'_, Vec<Delivery>>, &'static str> {
            self.0.lock().map_err(|_| "mailbox lock poisoned")
        }

        fn link(&self, recipient: &str, origin: &str, path: &str) -> Result<String, &'static str> {
            self.deliveries()?
                .iter()
                .rev()
                .filter(|(_, to, _)| to == recipient)
                .filter_map(|(_, _, body)| body.rsplit_once("\n\n")?.1.strip_prefix(origin))
                .find(|link| link.starts_with(path))
                .map(str::to_owned)
                .ok_or("missing delivered link")
        }
    }
    impl oteryn_notify::EmailSender for Mailbox {
        fn send<'a>(
            &'a self,
            email: &'a oteryn_notify::Email,
        ) -> oteryn_notify::NotifyFuture<'a, ()> {
            Box::pin(async move {
                let mut sent = self.deliveries()?;
                sent.push((email.id, email.recipient.clone(), email.text.clone()));
                if sent.len() == 1 {
                    return Err("temporary mail failure".into());
                }
                Ok(())
            })
        }
    }

    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    // The panels producer is absent on rollback. Restore its persisted row and
    // mail layout into the rollback schema, as left by the panels migration.
    sqlx::query(
        "ALTER TABLE account_email_changes
         ADD COLUMN initiated_by_staff boolean NOT NULL DEFAULT false,
         ADD COLUMN owner_approved_at timestamptz CHECK (owner_approved_at IS NULL OR initiated_by_staff)",
    )
    .execute(&db.pool)
    .await?;
    let origin = "https://portal.example.invalid";
    let service = Service {
        pool: db.pool.clone(),
        enabled: true,
        origin: origin.into(),
        security: Arc::new(TransactionalSecurity(Mfa::new(db.pool.clone(), [7; 32]))),
    };
    let app = || router(service.clone(), SessionLayer::new(db.pool.clone()), true);
    let mailbox = Arc::new(Mailbox::default());
    let worker = || Worker {
        service: service.clone(),
        sender: mailbox.clone(),
    };
    let password_hash = password::hash("test-password")?;
    let proof = "abcdef123456";
    let key_hash = password::hash(&recovery_key::normalize(proof))?;
    for (locale, session_byte) in [("en", "a"), ("pl", "b")] {
        let old = format!("{locale}-old@example.invalid");
        let new = format!("{locale}-new@example.invalid");
        let account: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
             VALUES($1,$2,'active',$3,now()) RETURNING id",
        )
        .bind(&old)
        .bind(&password_hash)
        .bind(locale)
        .fetch_one(&db.pool)
        .await?;
        sqlx::query(
            "INSERT INTO account_recovery_keys(account_id,key_hash,confirmed_at) VALUES($1,$2,now())",
        ).bind(account).bind(&key_hash).execute(&db.pool).await?;
        let proposal: Uuid = sqlx::query_scalar(
            "WITH proposal AS (
                INSERT INTO account_email_changes(account_id,kind,old_email,new_email,
                    confirmation_hash,revert_hash,immediate,apply_after,expires_at,revert_until,initiated_by_staff)
                VALUES($1,'primary',$2,$3,sha256(uuidv7()::text::bytea),sha256(uuidv7()::text::bytea),
                       false,now()+interval '6 days',now()+interval '7 days',now()+interval '29 days',true)
                RETURNING id
             )
             INSERT INTO account_email_change_mail(change_id,recipient,subject,body)
             SELECT id,$2,'Staff notice',$4 FROM proposal RETURNING change_id",
        ).bind(account).bind(&old).bind(&new)
            .bind(format!("Staff notice\n\n{new}\n\n{origin}/{locale}/account/security/email"))
            .fetch_one(&db.pool).await?;
        let account_email = || {
            sqlx::query_scalar::<_, String>("SELECT email FROM accounts WHERE id=$1")
                .bind(account)
                .fetch_one(&db.pool)
        };
        let raw = session_byte.repeat(64);
        let csrf = "c".repeat(64);
        let cookie = format!("{}={raw}", session::COOKIE_NAME);
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at)
             VALUES(sha256($1::bytea),$2,$3,'test',now()+interval '1 hour',now()+interval '2 hours')",
        ).bind(raw.as_bytes()).bind(account).bind(&csrf).execute(&db.pool).await?;

        if locale == "en" {
            let off = Worker {
                service: Service {
                    enabled: false,
                    ..service.clone()
                },
                sender: mailbox.clone(),
            };
            assert!(off.tick().await.is_err());
            assert!(mailbox.deliveries()?.is_empty());
            worker().tick().await?;
            let backed_off: bool = sqlx::query_scalar(
                "SELECT delivered_at IS NULL AND delivery_attempts=1 AND next_attempt_at>clock_timestamp()
                 FROM account_email_change_mail WHERE change_id=$1",
            ).bind(proposal).fetch_one(&db.pool).await?;
            assert!(backed_off);
            sqlx::query(
                "UPDATE account_email_change_mail SET next_attempt_at=now() WHERE change_id=$1",
            )
            .bind(proposal)
            .execute(&db.pool)
            .await?;
        }
        worker().tick().await?;
        if locale == "en" {
            let sent = mailbox.deliveries()?;
            assert_eq!(sent.len(), 2);
            assert_eq!(sent[0], sent[1]);
        }
        let path = mailbox.link(&old, origin, &format!("/{locale}/account/security/email"))?;
        let path = path.as_str();
        let browser = app();
        let page = browser
            .clone()
            .oneshot(req("GET", path, &cookie, "")?)
            .await?;
        assert_eq!(page.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(page.into_body(), 100_000).await?.to_vec())?;
        assert!(html.contains(&format!("<html lang=\"{locale}\">")));
        let form = |password: &str, key: &str| {
            format!(
                "email={new}&email_confirmation={new}&current_password={password}&proof={key}&recovery=true"
            )
        };
        let no_csrf = browser
            .clone()
            .oneshot(req("POST", path, &cookie, &form("test-password", proof))?)
            .await?;
        assert_eq!(no_csrf.status(), StatusCode::FORBIDDEN);
        for (password, key) in [("bad-password", proof), ("test-password", "bad-key")] {
            let denied = browser
                .clone()
                .oneshot(req(
                    "POST",
                    path,
                    &cookie,
                    &format!("_csrf={csrf}&{}", form(password, key)),
                )?)
                .await?;
            assert_eq!(denied.headers()[header::LOCATION], path);
        }
        let untouched: bool = sqlx::query_scalar(
            "SELECT c.cancelled_at IS NULL AND c.owner_approved_at IS NULL AND k.used_at IS NULL
             FROM account_email_changes c JOIN account_recovery_keys k USING(account_id) WHERE c.id=$1",
        ).bind(proposal).fetch_one(&db.pool).await?;
        assert!(untouched);

        let approve = browser
            .oneshot(req(
                "POST",
                path,
                &cookie,
                &format!("_csrf={csrf}&{}", form("test-password", proof)),
            )?)
            .await?;
        assert_eq!(
            approve.headers()[header::LOCATION],
            format!("/{locale}/email-change/recover")
        );
        worker().tick().await?;
        let confirm = mailbox.link(&new, origin, "/email-change/confirm/")?;
        let revert = mailbox.link(&old, origin, "/email-change/revert/")?;
        let browser = app();
        let confirmation = browser
            .clone()
            .oneshot(req("GET", &confirm, "", "")?)
            .await?;
        let guest_cookie = confirmation.headers()[header::SET_COOKIE]
            .to_str()?
            .split(';')
            .next()
            .ok_or("missing guest cookie")?
            .to_owned();
        let html = String::from_utf8(to_bytes(confirmation.into_body(), 100_000).await?.to_vec())?;
        let token = html
            .split("name=\"_csrf\" value=\"")
            .nth(1)
            .and_then(|value| value.split('"').next())
            .ok_or("missing confirmation CSRF")?;
        let token_form = format!("_csrf={token}");
        let confirmed = browser
            .clone()
            .oneshot(req("POST", &confirm, &guest_cookie, &token_form)?)
            .await?;
        assert_eq!(confirmed.status(), StatusCode::FOUND);
        assert_eq!(
            account_email().await?,
            old,
            "{locale}: confirmation must not install the address early"
        );
        let change: Uuid = sqlx::query_scalar(
            "SELECT c.id FROM account_email_changes c JOIN account_recovery_keys k USING(account_id)
             WHERE account_id=$1 AND c.initiated_by_staff AND c.owner_approved_at=c.created_at
               AND NOT c.immediate AND c.apply_after=c.owner_approved_at+interval '7 days'
               AND c.confirmed_at IS NOT NULL AND c.applied_at IS NULL AND c.cancelled_at IS NULL
               AND k.used_at IS NOT NULL AND EXISTS (
                   SELECT FROM account_email_changes proposal WHERE proposal.id=$2 AND proposal.cancelled_at IS NOT NULL
               ) AND NOT EXISTS (SELECT FROM web_sessions WHERE account_id=$1)",
        ).bind(account).bind(proposal).fetch_one(&db.pool).await?;

        // A fresh owner session with sudo can export both records during the wait.
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,sudo_until)
             VALUES(sha256($1::bytea),$2,$3,'test',now()+interval '1 hour',now()+interval '2 hours',now()+interval '5 min')",
        ).bind(raw.as_bytes()).bind(account).bind(&csrf).execute(&db.pool).await?;
        let download =
            export::stream_download(&db.pool, &export::ExportConfig { enabled: true }, &raw)
                .await
                .map_err(|status| status.to_string())?;
        let records: serde_json::Value =
            serde_json::from_slice(&to_bytes(download, 1024 * 1024).await?)?;
        let changes = records["account_email_changes"]
            .as_array()
            .ok_or("missing exported email changes")?;
        assert_eq!(changes.len(), 2);
        let approved = changes
            .iter()
            .find(|row| row["id"] == change.to_string())
            .ok_or("missing approved change in export")?;
        assert_eq!(approved["immediate"], false);
        assert!(approved["applied_at"].is_null());

        let replay = browser
            .clone()
            .oneshot(req("POST", &confirm, &guest_cookie, &token_form)?)
            .await?;
        assert!(
            replay.headers()[header::LOCATION]
                .to_str()?
                .ends_with(&confirm)
        );
        worker().tick().await?;
        assert_eq!(account_email().await?, old);
        sqlx::query("UPDATE account_email_changes SET apply_after=clock_timestamp() WHERE id=$1")
            .bind(change)
            .execute(&db.pool)
            .await?;
        worker().tick().await?;
        assert_eq!(account_email().await?, new);
        let applied = sqlx::query_scalar::<_, sqlx::types::time::OffsetDateTime>(
            "SELECT applied_at FROM account_email_changes WHERE id=$1",
        )
        .bind(change)
        .fetch_one(&db.pool)
        .await?;
        worker().tick().await?;
        assert_eq!(
            sqlx::query_scalar::<_, sqlx::types::time::OffsetDateTime>(
                "SELECT applied_at FROM account_email_changes WHERE id=$1",
            )
            .bind(change)
            .fetch_one(&db.pool)
            .await?,
            applied
        );
        let restored = browser
            .oneshot(req("POST", &revert, &guest_cookie, &token_form)?)
            .await?;
        assert!(
            restored.headers()[header::LOCATION]
                .to_str()?
                .ends_with("/login")
        );
        assert_eq!(account_email().await?, old);
    }
    db.close().await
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
