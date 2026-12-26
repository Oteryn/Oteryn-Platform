use super::{test_db as database, *};
use tower::ServiceExt;

#[test]
fn challenge_links_localized_retry_guidance_to_the_code_field() -> Result<(), askama::Error> {
    for (language, message) in [
        (Language::En, "The code could not be verified."),
        (Language::Pl, "Nie udało się potwierdzić kodu."),
    ] {
        let mut page = Page {
            failed: true,
            recovery_notice: String::new(),
            passkeys_enabled: false,
            recovery_links: RecoveryLinks::default(),
            secret: String::new(),
            codes: vec![],
            devices: vec![],
            remaining_codes: 0,
            native_enabled: false,
            native_devices: vec![],
            turnstile: Widget::default(),
            ..Page::new(language, "challenge", false)
        };
        let rendered = page.render()?;
        assert!(rendered.contains(&format!(
            "role=\"alert\" id=\"mfa-error\" tabindex=\"-1\" autofocus>{message}"
        )));
        assert!(rendered.contains("aria-describedby=\"mfa-error\" aria-invalid=\"true\""));
        page.failed = false;
        let rendered = page.render()?;
        assert!(!rendered.contains("id=\"mfa-error\""));
        assert!(!rendered.contains("aria-invalid"));
    }
    Ok(())
}

#[tokio::test]
async fn postgres_mfa_browser_csrf_limiter_and_login_challenge()
-> Result<(), Box<dyn std::error::Error>> {
    // Schema creation and migrations are setup, not the guarded flow; in a full
    // parallel test binary they contend with every other migrating test.
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        browser_flow(&db, BrowserFlow::Standard),
    )
    .await??;
    db.close().await?;
    Ok(())
}
#[tokio::test]
async fn grant_write_failure_withholds_login() -> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    browser_flow(&db, BrowserFlow::RejectGrant).await?;
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn r2_mfa_rotation_preserves_cookie_against_concurrent_verification()
-> Result<(), Box<dyn std::error::Error>> {
    use oteryn_identity::{login::RETURN_KEY, verify::token_hash};
    use std::time::Duration;

    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let (_, codes) = enroll_browser_account(&db, &mfa).await?;
    let verification_pool = db
        .pool
        .options()
        .clone()
        .max_connections(2)
        .connect_with((*db.pool.connect_options()).clone())
        .await?;
    let verification = oteryn_web::router(
        oteryn_web::AppState {
            db: verification_pool.clone(),
        },
        "static",
    );
    let app = compose(
        Router::new(),
        db.pool.clone(),
        mfa,
        SessionLayer::new(db.pool.clone()),
        false,
    );
    let old_token = "a".repeat(64);
    let csrf = "b".repeat(64);
    let target = concat!(
        "/oauth/challenge?client_id=native-test&challenge_id=019ad000-0000-7000-8000-000000000001",
        "&redirect_uri=http%3A%2F%2F127.0.0.1%3A50123%2Fcallback&state=c2VsZWN0ZWQ",
    );
    let session_id: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO web_sessions(id_hash,csrf_token,data,user_agent_summary,idle_expires_at,absolute_expires_at)
         VALUES($1,$2,jsonb_build_object($3::text,$4::text,'discard',true),'regression',
                now()+interval '1 hour',now()+interval '1 day') RETURNING session_id",
    )
    .bind(token_hash(&old_token)).bind(&csrf).bind(RETURN_KEY).bind(target)
    .fetch_one(&db.pool).await?;
    let id: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,locale) VALUES('verify-mfa@example.test',$1,'en') RETURNING id",
    ).bind(oteryn_identity::password::hash("verify password")?).fetch_one(&db.pool).await?;
    let email_token = "c".repeat(64);
    sqlx::query(
        "INSERT INTO account_email_tokens(account_id,token_hash,purpose,expires_at)
                 VALUES($1,$2,'verify_email',now()+interval '1 hour')",
    )
    .bind(id)
    .bind(token_hash(&email_token))
    .execute(&db.pool)
    .await?;
    let old_cookie = format!("{}={old_token}", session::COOKIE_NAME);
    let peer = ConnectInfo("192.0.2.81:1234".parse::<SocketAddr>()?);
    let post = |path: &str, cookie: &str, token: &str| {
        axum::http::Request::post(path)
            .header(header::COOKIE, cookie)
            .header("x-csrf-token", token)
            .extension(peer)
    };

    // Hold verification after it resolves the old session and passes CSRF.
    let mut blocker = verification_pool.begin().await?;
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(id)
        .fetch_one(&mut *blocker)
        .await?;
    let verify_request = post(
        &format!("/en/verify-email?token={email_token}"),
        &old_cookie,
        &csrf,
    )
    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
    .body(axum::body::Body::from("password=verify+password"))?;
    let verifying = tokio::spawn(verification.oneshot(verify_request));
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(blocker_pid)
            .fetch_one(&db.pool)
            .await?;
            if waiting {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;

    let challenge = app
        .clone()
        .oneshot(
            post("/en/login", &old_cookie, &csrf)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(axum::body::Body::from(
                    "email=browser%40example.test&password=test+password",
                ))?,
        )
        .await?;
    blocker.rollback().await?;
    let verified = tokio::time::timeout(Duration::from_secs(5), verifying).await???;
    assert_eq!(challenge.status(), StatusCode::FOUND);
    assert_eq!(challenge.headers()[header::LOCATION], "/en/mfa/challenge");
    assert_eq!(verified.status(), StatusCode::OK);
    assert!(
        !verified.headers().contains_key(header::SET_COOKIE),
        "verification resolved against the old token must not issue a guest cookie"
    );
    let challenge_cookie = challenge.headers()[header::SET_COOKIE]
        .to_str()?
        .split(';')
        .next()
        .ok_or("challenge cookie")?;
    assert_ne!(challenge_cookie, old_cookie);
    let (current_id, rotated_csrf, discarded): (uuid::Uuid, String, bool) = sqlx::query_as(
        "SELECT session_id,csrf_token,data ? 'discard' FROM web_sessions WHERE account_id IS NULL",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(current_id, session_id);
    assert_ne!(rotated_csrf, csrf);
    assert!(!discarded);

    let answer = |cookie: &str, token: &str| {
        post("/en/mfa/challenge", cookie, token)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(axum::body::Body::from(format!("code={}", codes[0])))
    };
    let refused = app.clone().oneshot(answer(&old_cookie, &csrf)?).await?;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    assert!(!refused.headers().contains_key(header::SET_COOKIE));
    let accepted = app
        .oneshot(answer(challenge_cookie, &rotated_csrf)?)
        .await?;
    assert_eq!(accepted.status(), StatusCode::FOUND);
    assert_eq!(accepted.headers()[header::LOCATION], target);
    assert!(accepted.headers().contains_key(header::SET_COOKIE));
    verification_pool.close().await;
    db.close().await
}

#[tokio::test]
async fn postgres_mfa_login_survives_verification_winning() -> Result<(), Box<dyn std::error::Error>>
{
    use oteryn_identity::{login::RETURN_KEY, verify::token_hash};
    use std::time::Duration;

    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let (account, codes) = enroll_browser_account(&db, &mfa).await?;
    let other_pool = db
        .pool
        .options()
        .clone()
        .max_connections(2)
        .connect_with((*db.pool.connect_options()).clone())
        .await?;
    let verification = oteryn_web::router(
        oteryn_web::AppState {
            db: other_pool.clone(),
        },
        "static",
    );
    let app = compose(
        Router::new(),
        db.pool.clone(),
        mfa,
        SessionLayer::new(db.pool.clone()),
        false,
    );
    let old_token = "d".repeat(64);
    let csrf = "e".repeat(64);
    let target = concat!(
        "/oauth/challenge?client_id=native-test&challenge_id=019ad000-0000-7000-8000-000000000002",
        "&redirect_uri=http%3A%2F%2F127.0.0.1%3A50123%2Fcallback&state=c2VsZWN0ZWQ",
    );
    let old_id: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO web_sessions(id_hash,csrf_token,data,user_agent_summary,idle_expires_at,absolute_expires_at)
         VALUES($1,$2,jsonb_build_object($3::text,$4::text,'discard',true),'regression',
                now()+interval '1 hour',now()+interval '1 day') RETURNING session_id",
    )
    .bind(token_hash(&old_token))
    .bind(&csrf)
    .bind(RETURN_KEY)
    .bind(target)
    .fetch_one(&db.pool)
    .await?;
    let verifying_account: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,locale) VALUES('verify-first@example.test',$1,'en') RETURNING id",
    )
    .bind(oteryn_identity::password::hash("verify password")?)
    .fetch_one(&db.pool)
    .await?;
    let email_token = "f".repeat(64);
    sqlx::query(
        "INSERT INTO account_email_tokens(account_id,token_hash,purpose,expires_at)
         VALUES($1,$2,'verify_email',now()+interval '1 hour')",
    )
    .bind(verifying_account)
    .bind(token_hash(&email_token))
    .execute(&db.pool)
    .await?;
    let old_cookie = format!("{}={old_token}", session::COOKIE_NAME);
    let peer = ConnectInfo("192.0.2.82:1234".parse::<SocketAddr>()?);
    let post = |path: &str, cookie: &str, token: &str| {
        axum::http::Request::post(path)
            .header(header::COOKIE, cookie)
            .header("x-csrf-token", token)
            .extension(peer)
    };

    // Ordered transactions: hold the account lock that MFA takes after the
    // login request resolved the guest session and passed CSRF.
    let mut blocker = other_pool.begin().await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(account)
        .fetch_one(&mut *blocker)
        .await?;
    let logging_in = tokio::spawn(
        app.clone().oneshot(
            post("/en/login", &old_cookie, &csrf)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(axum::body::Body::from(
                    "email=browser%40example.test&password=test+password",
                ))?,
        ),
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT FROM pg_stat_activity
                 WHERE pg_backend_pid()=ANY(pg_blocking_pids(pid)))",
            )
            .fetch_one(&mut *blocker)
            .await?;
            if waiting {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| "login never waited for the account lock")??;
    // Verification wins and deletes the guest row the login request resolved.
    let verified = verification
        .oneshot(
            post(
                &format!("/en/verify-email?token={email_token}"),
                &old_cookie,
                &csrf,
            )
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(axum::body::Body::from("password=verify+password"))?,
        )
        .await?;
    assert_eq!(verified.status(), StatusCode::OK);
    let old_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT FROM web_sessions WHERE session_id=$1)")
            .bind(old_id)
            .fetch_one(&mut *blocker)
            .await?;
    assert!(!old_exists);
    blocker.rollback().await?;

    let challenge = tokio::time::timeout(Duration::from_secs(5), logging_in)
        .await
        .map_err(|_| "login did not finish")???;
    assert_eq!(challenge.status(), StatusCode::FOUND);
    assert_eq!(challenge.headers()[header::LOCATION], "/en/mfa/challenge");
    let challenge_cookie = challenge.headers()[header::SET_COOKIE]
        .to_str()?
        .split(';')
        .next()
        .ok_or("challenge cookie")?;
    let (_, challenge_token) = challenge_cookie.split_once('=').ok_or("session token")?;
    let (new_id, new_csrf, anonymous, discarded): (uuid::Uuid, String, bool, bool) =
        sqlx::query_as(
            "SELECT session_id,csrf_token,account_id IS NULL,data ? 'discard'
             FROM web_sessions WHERE id_hash=$1",
        )
        .bind(token_hash(challenge_token))
        .fetch_one(&db.pool)
        .await?;
    assert_ne!(new_id, old_id);
    assert_ne!(new_csrf, csrf);
    assert!(anonymous && !discarded);

    let answer = |cookie: &str, token: &str| {
        post("/en/mfa/challenge", cookie, token)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(axum::body::Body::from(format!("code={}", codes[0])))
    };
    let forged = app
        .clone()
        .oneshot(answer(challenge_cookie, &csrf)?)
        .await?;
    assert_eq!(forged.status(), StatusCode::FORBIDDEN);
    let accepted = app.oneshot(answer(challenge_cookie, &new_csrf)?).await?;
    assert_eq!(accepted.status(), StatusCode::FOUND);
    assert_eq!(accepted.headers()[header::LOCATION], target);
    let signed_in: Option<uuid::Uuid> =
        sqlx::query_scalar("SELECT account_id FROM web_sessions WHERE session_id=$1")
            .bind(new_id)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(signed_in, Some(account));
    other_pool.close().await;
    db.close().await
}

#[tokio::test]
async fn postgres_password_login_recovers_after_verification_with_mfa_off()
-> Result<(), Box<dyn std::error::Error>> {
    password_login_after_verification(false).await
}

#[tokio::test]
async fn postgres_password_login_recovers_after_verification_with_mfa_on()
-> Result<(), Box<dyn std::error::Error>> {
    password_login_after_verification(true).await
}

async fn password_login_after_verification(
    mfa_enabled: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    use axum::{body::Body, http::Request};
    use oteryn_identity::{
        sessions::{Actor, Sessions, staff_sessions},
        verify::token_hash,
    };
    use std::time::Duration;
    use tokio::sync::oneshot;

    const CHILD: &str = "OTERYN_TEST_PASSWORD_LOGIN_AFTER_VERIFICATION_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let flag = if mfa_enabled { "on" } else { "off" };
        let test = format!(
            "mfa_http::tests::postgres_password_login_recovers_after_verification_with_mfa_{flag}"
        );
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", &test])
            .env(CHILD, "1")
            .env("OTERYN_ACCOUNT_LOGIN", "true")
            .env("OTERYN_ACCOUNT_MFA", mfa_enabled.to_string())
            .env("OTERYN_MFA_KEY", "07".repeat(32))
            .env("OTERYN_ACCOUNT_SESSIONS", "true")
            .output()?;
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }

    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let other_pool = db
        .pool
        .options()
        .clone()
        .connect_with((*db.pool.connect_options()).clone())
        .await?;
    let verification = oteryn_web::router(
        oteryn_web::AppState {
            db: other_pool.clone(),
        },
        "static",
    );
    let login_router = |pool: &PgPool| {
        configured(
            crate::login_http::configured_router(pool.clone()),
            pool.clone(),
            None,
        )
    };
    let app = login_router(&db.pool).await?;
    let password = oteryn_identity::password::hash("test password")?;

    let legacy = oteryn_identity::password::PasswordConfig {
        memory_kib: 8192,
        iterations: 1,
        parallelism: 1,
    }
    .hash("test password")?;

    for (index, (lang, stale)) in [("en", false), ("pl", false), ("en", true), ("pl", true)]
        .into_iter()
        .enumerate()
    {
        let email = format!("password-login-{index}@example.test");
        let account: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
             VALUES($1,$2,'active',now(),$3) RETURNING id",
        )
        .bind(&email)
        .bind(if lang == "pl" { &legacy } else { &password })
        .bind(lang)
        .fetch_one(&db.pool)
        .await?;
        let guest = format!("{index:064x}");
        let csrf = "b".repeat(64);
        let old_id: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO web_sessions(id_hash,csrf_token,data,user_agent_summary,idle_expires_at,absolute_expires_at)
             VALUES($1,$2,'{\"discard\":true}','old guest',now()+interval '1 hour',now()+interval '1 day')
             RETURNING session_id",
        ).bind(token_hash(&guest)).bind(&csrf).fetch_one(&db.pool).await?;
        let email_token = format!("{:064x}", index + 10);
        sqlx::query(
            "WITH pending AS (
                INSERT INTO accounts(email,password_hash,locale) VALUES($1,$4,$2) RETURNING id
             )
             INSERT INTO account_email_tokens(account_id,token_hash,purpose,expires_at)
             SELECT id,$3,'verify_email',now()+interval '1 hour' FROM pending",
        )
        .bind(format!("verify-password-login-{index}@example.test"))
        .bind(lang)
        .bind(token_hash(&email_token))
        .bind(oteryn_identity::password::hash("verify password")?)
        .execute(&other_pool)
        .await?;

        let old_cookie = format!("{}={guest}", session::COOKIE_NAME);
        let path = format!("/{lang}/login");
        let peer = ConnectInfo(SocketAddr::from((
            [192, 0, 2, 40 + u8::try_from(index)?],
            1234,
        )));
        let post = |path: &str, cookie: &str, csrf: &str| {
            Request::post(path)
                .header(header::COOKIE, cookie)
                .header("x-csrf-token", csrf)
                .extension(peer)
        };
        let form = format!("email={email}&password=test+password");
        let login = |cookie: &str, csrf: &str, body| {
            post(&path, cookie, csrf)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::USER_AGENT, &email)
                .body(body)
        };
        let forbidden = app
            .clone()
            .oneshot(login(&old_cookie, &guest, Body::from(form.clone()))?)
            .await?;
        assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);

        if !mfa_enabled {
            let response = app
                .clone()
                .oneshot(Request::get(format!("/{lang}/mfa/challenge")).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            let page = app
                .clone()
                .oneshot(
                    Request::get(path.as_str())
                        .header(header::COOKIE, &old_cookie)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(page.status(), StatusCode::OK);
            let html = axum::body::to_bytes(page.into_body(), 32_768).await?;
            assert!(!std::str::from_utf8(&html)?.contains(&format!("/{lang}/mfa")));
        }

        // A header supplies CSRF, so polling the form body means admission already succeeded.
        let (admitted, admission) = oneshot::channel();
        let (resume, resumed) = oneshot::channel();
        let paused_form = form.clone();
        let paused = Body::from_stream(futures_util::stream::once(async move {
            admitted
                .send(())
                .map_err(|()| std::io::Error::other("login test stopped"))?;
            resumed.await?;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(paused_form)
        }));
        let logging_in = tokio::spawn(app.clone().oneshot(login(&old_cookie, &csrf, paused)?));
        tokio::time::timeout(Duration::from_secs(5), admission).await??;
        let verified = verification
            .clone()
            .oneshot(
                post(
                    &format!("/{lang}/verify-email?token={email_token}"),
                    &old_cookie,
                    &csrf,
                )
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("password=verify+password"))?,
            )
            .await?;
        assert_eq!(verified.status(), StatusCode::OK);
        assert!(
            !sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT FROM web_sessions WHERE session_id=$1)",
            )
            .bind(old_id)
            .fetch_one(&other_pool)
            .await?
        );

        if stale && lang == "en" {
            // Advance the credential fence when the fresh guest is inserted, after proof issuance.
            sqlx::raw_sql(
                "CREATE FUNCTION advance_login_generation() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN
                     UPDATE accounts SET native_security_generation=native_security_generation+1
                     WHERE email=NEW.user_agent_summary;
                     RETURN NEW;
                 END $$;
                 CREATE TRIGGER advance_login_generation AFTER INSERT ON web_sessions
                 FOR EACH ROW WHEN (NEW.account_id IS NULL)
                 EXECUTE FUNCTION advance_login_generation()",
            )
            .execute(&other_pool)
            .await?;
        }
        let before = oteryn_identity::password::hash_stats().started;
        resume
            .send(())
            .map_err(|()| "login stopped before verification committed")?;
        let response = tokio::time::timeout(Duration::from_secs(8), logging_in).await???;

        assert_eq!(oteryn_identity::password::hash_stats().started - before, 1);
        let stored: String = sqlx::query_scalar("SELECT password_hash FROM accounts WHERE id=$1")
            .bind(account)
            .fetch_one(&db.pool)
            .await?;
        assert!(!oteryn_identity::password::needs_rehash(&stored));
        assert!(oteryn_identity::password::verify("test password", &stored));
        let worker = login_router(&other_pool).await?;
        let replay = worker
            .clone()
            .oneshot(login(&old_cookie, &csrf, Body::from(form.clone()))?)
            .await?;
        assert_eq!(replay.status(), StatusCode::FORBIDDEN);
        assert!(!replay.headers().contains_key(header::SET_COOKIE));
        let response = if stale {
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert!(!sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT FROM web_sessions WHERE account_id=$1)
                     OR EXISTS(SELECT FROM security_events WHERE account_id=$1 AND kind='login_succeeded')",
            ).bind(account).fetch_one(&other_pool).await?);
            let retry_cookie = response.headers()[header::SET_COOKIE]
                .to_str()?
                .split(';')
                .next()
                .ok_or("missing fresh guest cookie")?;
            let (_, retry_token) = retry_cookie.split_once('=').ok_or("missing guest token")?;
            let retry_csrf: String = sqlx::query_scalar(
                "SELECT csrf_token FROM web_sessions WHERE id_hash=$1 AND account_id IS NULL",
            )
            .bind(token_hash(retry_token))
            .fetch_one(&other_pool)
            .await?;
            worker
                .clone()
                .oneshot(login(retry_cookie, &retry_csrf, Body::from(form))?)
                .await?
        } else {
            response
        };

        assert_eq!(
            response.status(),
            StatusCode::FOUND,
            "{lang}, MFA={mfa_enabled}"
        );
        assert_eq!(response.headers()[header::LOCATION], format!("/{lang}/"));
        let new_cookie = response.headers()[header::SET_COOKIE]
            .to_str()?
            .split(';')
            .next()
            .ok_or("missing session cookie")?;
        let (_, token) = new_cookie.split_once('=').ok_or("missing session token")?;
        let hash = token_hash(token);
        let (new_id, new_csrf, discarded, current): (uuid::Uuid, String, bool, bool) = sqlx::query_as(
            "SELECT session_id,csrf_token,NOT(data ? 'discard'),authorization_generation=native_security_generation
             FROM web_sessions JOIN accounts ON accounts.id=web_sessions.account_id
             WHERE id_hash=$1 AND account_id=$2",
        ).bind(&hash).bind(account).fetch_one(&other_pool).await?;
        assert_ne!(new_id, old_id);
        assert_ne!(new_csrf, csrf);
        assert!(discarded && current);

        let sessions_path = format!("/{lang}/account/sessions");
        let reopened = crate::sessions_http::configured(Router::new(), other_pool.clone())
            .oneshot(
                Request::get(sessions_path.as_str())
                    .header(header::COOKIE, new_cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(reopened.status(), StatusCode::OK);
        let html = axum::body::to_bytes(reopened.into_body(), 32_768).await?;
        assert!(
            std::str::from_utf8(&html)?.contains(&format!("action=\"{sessions_path}/{new_id}\""))
        );
        let (sessions, history) = Sessions {
            pool: other_pool.clone(),
        }
        .list(&Actor { account, hash })
        .await
        .map_err(|error| error.to_string())?;
        assert_eq!(sessions.len(), 1);
        assert!(sessions[0].current);
        assert_eq!(
            history
                .iter()
                .filter(|event| event.kind == "login_succeeded")
                .count(),
            1
        );
        let staff = staff_sessions(&other_pool, account).await?;
        assert_eq!(staff.len(), 1);
        assert_eq!(staff[0].0, "web");
    }
    other_pool.close().await;
    db.close().await
}

#[tokio::test]
async fn r3_native_mfa_return_survives_concurrent_checkout()
-> Result<(), Box<dyn std::error::Error>> {
    const CHILD: &str = "OTERYN_R3_MFA_CHECKOUT_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "mfa_http::tests::r3_native_mfa_return_survives_concurrent_checkout",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("OTERYN_ACCOUNT_LOGIN", "true")
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{stderr}"
        );
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    browser_flow(&db, BrowserFlow::NativeWithCheckout).await?;
    db.close().await
}

#[derive(PartialEq, Eq)]
enum BrowserFlow {
    Standard,
    RejectGrant,
    NativeWithCheckout,
}

async fn browser_flow(
    db: &database::Database,
    flow: BrowserFlow,
) -> Result<(), Box<dyn std::error::Error>> {
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let id:uuid::Uuid=sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES('browser@example.test',$1,'active','en',now()) RETURNING id").bind(oteryn_identity::password::hash("test password")?).fetch_one(&db.pool).await?;
    let enrollment = mfa.enroll(id, "test password").await?.ok_or("enrollment")?;
    let secret = totp_rs::Secret::try_from_base32(&enrollment.secret)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let code = totp_rs::Builder::new()
        .with_secret(secret)
        .build()?
        .generate(now)
        .to_string();
    let codes = mfa
        .confirm(id, "test password", &code)
        .await?
        .ok_or("confirm")?;
    let mut layer = SessionLayer::new(db.pool.clone());
    layer.csrf.trusted_origins = vec!["https://portal.example.test".into()];
    let app = crate::login_http::tests::with_report_routes(
        compose(Router::new(), db.pool.clone(), mfa.clone(), layer, false),
        &db.pool,
        id,
        true,
    );
    let report = "/en/account/journal/reports?week=1794787200";
    let query = serde_urlencoded::to_string([("report", report)])?;
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri(format!("/en/login?{query}"))
                .body(axum::body::Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response
        .headers()
        .get(header::SET_COOKIE)
        .ok_or("cookie")?
        .to_str()?
        .split(';')
        .next()
        .ok_or("cookie")?
        .to_owned();
    let bytes = axum::body::to_bytes(response.into_body(), 32768).await?;
    let body = String::from_utf8(bytes.to_vec())?;
    let csrf = body
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .and_then(|v| v.split('"').next())
        .ok_or("csrf")?;
    let mut login_path = "/en/login".to_owned();
    let request = |path: &str, token: &str| -> Result<_, Box<dyn std::error::Error>> {
        Ok(axum::http::Request::builder()
            .method("POST")
            .uri(path)
            .header(header::COOKIE, &cookie)
            .header(header::ORIGIN, "https://portal.example.test")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .extension(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>()?))
            .body(axum::body::Body::from(format!(
                "_csrf={token}&email=browser%40example.test&password=test+password"
            )))?)
    };
    let original_session: uuid::Uuid = sqlx::query_scalar("SELECT session_id FROM web_sessions")
        .fetch_one(&db.pool)
        .await?;
    let remembered: Option<String> = sqlx::query_scalar(
        "SELECT data->>'oauth_return' FROM web_sessions WHERE account_id IS NULL",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(remembered, None);
    assert!(body.contains(&format!("action=\"/en/login?{query}\"")));

    // A stored authorize target survives the challenge rotation and is the
    // post-MFA destination, consumed once.
    let target = "/oauth/authorize?response_type=code&client_id=c&state=s";
    let native = uuid::Uuid::now_v7();
    let reject_grant = flow == BrowserFlow::RejectGrant;
    if flow != BrowserFlow::Standard {
        login_path.push_str(&format!("?native_login={native}"));
    }
    let fallback = if reject_grant {
        oteryn_payments::coin::checkout_path(uuid::Uuid::now_v7())
    } else if flow == BrowserFlow::NativeWithCheckout {
        "/oauth/authorize?state=other".to_owned()
    } else {
        target.to_owned()
    };
    sqlx::query(
        "UPDATE web_sessions SET data=data||jsonb_build_object('oauth_return',$1::text,
        'referral.code','invite-code','native_login_attempts',jsonb_build_array(
            jsonb_build_object('id',$2::uuid,'target',$3::text))) WHERE account_id IS NULL",
    )
    .bind(&fallback)
    .bind(native)
    .bind(target)
    .execute(&db.pool)
    .await?;
    let stored = || {
        sqlx::query_scalar::<_, Option<String>>(
            "SELECT string_agg(data->>'mfa_return', ',') FROM web_sessions",
        )
        .fetch_one(&db.pool)
    };
    for _ in 0..4 {
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::post("/en/login")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action='mfa.http_refused'")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(count, 0, "anonymous mfa audit rows");
    let refused = app.clone().oneshot(request(&login_path, "bad")?).await?;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let response = app.clone().oneshot(request(&login_path, csrf)?).await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    // A native sign-in keeps its selection on the challenge.
    assert_eq!(
        response.headers().get(header::LOCATION).ok_or("location")?,
        login_path.replacen("/login", "/mfa/challenge", 1).as_str()
    );
    assert_eq!(
        sqlx::query_scalar::<_, uuid::Uuid>("SELECT session_id FROM web_sessions")
            .fetch_one(&db.pool)
            .await?,
        original_session
    );
    let cookie = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .rfind(|v| v.starts_with(session::COOKIE_NAME) && !v.contains("Max-Age=0"))
        .ok_or("rotated")?
        .split(';')
        .next()
        .ok_or("cookie")?;
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/en/mfa/challenge")
                .header(header::COOKIE, cookie)
                .body(axum::body::Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CACHE_CONTROL)
            .ok_or("cache")?,
        "no-store, private"
    );
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id IS NOT NULL")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(count, 0);
    let body = String::from_utf8(
        axum::body::to_bytes(response.into_body(), 32768)
            .await?
            .to_vec(),
    )?;
    let csrf = body
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .and_then(|v| v.split('"').next())
        .ok_or("csrf")?;
    let challenge_request = |code: &str| -> Result<_, Box<dyn std::error::Error>> {
        Ok(axum::http::Request::builder()
            .method("POST")
            .uri("/en/mfa/challenge")
            .header(header::COOKIE, cookie)
            .header(header::USER_AGENT, "Completing browser")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .extension(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>()?))
            .body(axum::body::Body::from(format!(
                "_csrf={csrf}&code={code}&remember=yes"
            )))?)
    };
    assert_eq!(stored().await?.as_deref(), Some(target));
    let refused = app.clone().oneshot(challenge_request("bad")?).await?;
    assert_eq!(refused.status(), StatusCode::FOUND);
    assert_eq!(refused.headers()[header::LOCATION], "/en/mfa/challenge");
    assert_eq!(stored().await?.as_deref(), Some(target));
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE actor=$1 AND action='mfa.refused'",
    )
    .bind(id)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(audited, 1);
    if reject_grant {
        sqlx::query("ALTER TABLE web_sessions ADD CONSTRAINT refuse_mfa_grant CHECK (COALESCE(data->>'mfa_grant','') = '')")
            .execute(&db.pool)
            .await?;
        let response = app.clone().oneshot(challenge_request(&codes[0])?).await?;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let authenticated: i64 =
            sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id=$1")
                .bind(id)
                .fetch_one(&db.pool)
                .await?;
        assert_eq!(
            authenticated, 0,
            "failed grant must leave no authenticated session"
        );
        for value in response.headers().get_all(header::SET_COOKIE) {
            assert!(
                value.to_str()?.contains("Max-Age=0"),
                "failed login must withhold new cookies"
            );
        }
        sqlx::query("ALTER TABLE web_sessions DROP CONSTRAINT refuse_mfa_grant")
            .execute(&db.pool)
            .await?;
    }
    let concurrent_checkout = if flow == BrowserFlow::NativeWithCheckout {
        use oteryn_characters::{lcfa, overview::Accounts};
        use oteryn_payments::{TestProvider, coin::CoinSettings, coin_store::CoinPurchases};
        use std::sync::Arc;

        let pool = db.pool.clone();
        let host = crate::coin_purchases::Host {
            pool: pool.clone(),
            oauth: Default::default(),
            projection: lcfa::Projection::new(
                pool.clone(),
                lcfa::Settings::default(),
                Arc::new(Accounts(pool.clone())),
            ),
        };
        let coins = CoinPurchases::new(
            pool.clone(),
            CoinSettings {
                enabled: true,
                origin: "https://portal.example.test".into(),
                environment: "testing".into(),
                ..Default::default()
            },
            TestProvider::new(&[7; 32])?,
            Arc::new(host),
        );
        let checkout = format!(
            "{}?lang=en",
            oteryn_payments::coin::checkout_path(uuid::Uuid::now_v7())
        );
        let response = oteryn_payments::coin_http::router(pool, Some(Arc::new(coins)))
            .oneshot(
                axum::http::Request::get(&checkout)
                    .header(header::COOKIE, cookie)
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], "/en/login");
        let stored_checkout: String = sqlx::query_scalar(
            "SELECT data->>'oauth_return' FROM web_sessions WHERE session_id=$1 AND account_id IS NULL",
        )
        .bind(original_session)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(stored_checkout, checkout);
        Some(checkout)
    } else {
        None
    };
    let accepted = app.clone().oneshot(challenge_request(&codes[0])?).await?;
    assert_eq!(accepted.status(), StatusCode::FOUND);
    assert_eq!(
        accepted.headers().get(header::LOCATION).ok_or("location")?,
        target
    );
    assert_eq!(stored().await?, None);
    let remaining: Option<String> =
        sqlx::query_scalar("SELECT data->>'oauth_return' FROM web_sessions WHERE account_id=$1")
            .bind(id)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(
        remaining,
        concurrent_checkout.or_else(|| reject_grant.then_some(fallback))
    );
    assert!(
        accepted
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .any(|v| v.starts_with(TRUSTED) && v.contains("Secure; HttpOnly; SameSite=Lax"))
    );
    let referral: Option<String> =
        sqlx::query_scalar("SELECT data->>'referral.code' FROM web_sessions WHERE account_id=$1")
            .bind(id)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(
        referral.as_deref(),
        Some("invite-code"),
        "pending referral after MFA login"
    );
    let grant: String =
        sqlx::query_scalar("SELECT data->>'mfa_grant' FROM web_sessions WHERE account_id=$1")
            .bind(id)
            .fetch_one(&db.pool)
            .await?;
    assert!(mfa.satisfied(id, &grant).await?);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM security_events WHERE account_id=$1 AND kind='login_succeeded'"
        )
        .bind(id)
        .fetch_one(&db.pool)
        .await?,
        1
    );
    let security: Vec<(String, i64)> = sqlx::query_as(
        "SELECT template_kind,count(*) FROM email_outbox
         WHERE account_id=$1 AND category='security' GROUP BY template_kind ORDER BY template_kind",
    )
    .bind(id)
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(
        security,
        [("new-device".into(), 1), ("totp-confirmed".into(), 1)]
    );
    let metadata: (String, String) = sqlx::query_as(
        "SELECT device,host(ip) FROM security_events WHERE account_id=$1 AND kind='login_succeeded'")
        .bind(id).fetch_one(&db.pool).await?;
    assert_eq!(metadata, ("Completing browser".into(), "127.0.0.1".into()));
    let authenticated_cookie = accepted
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|v| v.starts_with(session::COOKIE_NAME) && !v.contains("Max-Age=0"))
        .and_then(|v| v.split(';').next())
        .ok_or("authenticated cookie")?;
    let authenticated_csrf: String =
        sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE account_id=$1")
            .bind(id)
            .fetch_one(&db.pool)
            .await?;
    let device = mfa.devices(id).await?.pop().ok_or("remembered device")?;
    let rename = axum::http::Request::post("/en/mfa/devices/rename")
        .header(header::COOKIE, authenticated_cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .extension(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>()?))
        .body(axum::body::Body::from(format!(
            "_csrf={authenticated_csrf}&device={device}&label=%3CHome%3E"
        )))?;
    assert_eq!(
        app.clone().oneshot(rename).await?.status(),
        StatusCode::FOUND
    );
    let settings = app
        .clone()
        .oneshot(
            axum::http::Request::get("/en/mfa")
                .header(header::COOKIE, authenticated_cookie)
                .body(axum::body::Body::empty())?,
        )
        .await?;
    let html = String::from_utf8(
        axum::body::to_bytes(settings.into_body(), 65536)
            .await?
            .to_vec(),
    )?;
    assert!(html.contains("Home") && !html.contains("<Home>"));
    let remove_request = || -> Result<_, Box<dyn std::error::Error>> {
        Ok(axum::http::Request::post("/en/mfa/devices")
            .header(header::COOKIE, authenticated_cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .extension(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>()?))
            .body(axum::body::Body::from(format!(
                "_csrf={authenticated_csrf}&device={device}"
            )))?)
    };
    sqlx::raw_sql(
        "CREATE FUNCTION refuse_browser_reissue() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'test refusal of browser reissue'; END $$;
         CREATE TRIGGER refuse_browser_reissue BEFORE UPDATE OF id_hash ON web_sessions
         FOR EACH ROW WHEN (OLD.id_hash IS DISTINCT FROM NEW.id_hash)
         EXECUTE FUNCTION refuse_browser_reissue();",
    )
    .execute(&db.pool)
    .await?;
    let failed = app.clone().oneshot(remove_request()?).await?;
    assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        mfa.devices(id).await?.as_slice(),
        std::slice::from_ref(&device)
    );
    sqlx::query("DROP TRIGGER refuse_browser_reissue ON web_sessions")
        .execute(&db.pool)
        .await?;
    let response = app.clone().oneshot(remove_request()?).await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        response.headers()[header::LOCATION],
        "/en/mfa#remembered-devices"
    );
    assert!(mfa.devices(id).await?.is_empty());
    let rotated_cookie = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find(|value| value.starts_with(session::COOKIE_NAME) && !value.contains("Max-Age=0"))
        .and_then(|value| value.split(';').next())
        .ok_or("rotated session cookie")?
        .to_owned();
    assert_ne!(rotated_cookie, authenticated_cookie);
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::get("/en/mfa")
                .header(header::COOKIE, rotated_cookie)
                .body(axum::body::Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let settings = String::from_utf8(
        axum::body::to_bytes(response.into_body(), 32768)
            .await?
            .to_vec(),
    )?;
    assert!(
        !settings.contains("action=\"/en/mfa/enroll\""),
        "device removal offered enrollment"
    );
    let stale = app.clone().oneshot(challenge_request(&codes[1])?).await?;
    assert_eq!(stale.status(), StatusCode::FORBIDDEN);
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/en/mfa/challenge")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(axum::body::Body::from("code=bad"))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    Ok(())
}

async fn enroll_browser_account(
    db: &database::Database,
    mfa: &Mfa,
) -> Result<(uuid::Uuid, Vec<String>), Box<dyn std::error::Error>> {
    let id: uuid::Uuid = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES('browser@example.test',$1,'active','en',now()) RETURNING id").bind(oteryn_identity::password::hash("test password")?).fetch_one(&db.pool).await?;
    let enrollment = mfa.enroll(id, "test password").await?.ok_or("enrollment")?;
    let secret = totp_rs::Secret::try_from_base32(&enrollment.secret)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let code = totp_rs::Builder::new()
        .with_secret(secret)
        .build()?
        .generate(now)
        .to_string();
    let codes = mfa
        .confirm(id, "test password", &code)
        .await?
        .ok_or("confirm")?;
    Ok((id, codes))
}

#[tokio::test]
async fn postgres_mfa_limits_and_missing_transport() -> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let context = Context {
        native_enabled: false,
        mfa: Mfa::new(db.pool.clone(), [7; 32]),
        limiter: RateLimiter::new(db.pool.clone()),
    };
    let peer = Some(Extension(ConnectInfo(
        "127.0.0.1:4321".parse::<SocketAddr>()?,
    )));
    for _ in 0..5 {
        assert!(
            charge(
                &context.limiter,
                peer,
                &HeaderMap::new(),
                Language::En,
                (None, Some("pending-account".into()), None),
                &[NamedPolicy::IdentityMfaChallenge]
            )
            .await
            .is_ok()
        );
    }
    let response = charge(
        &context.limiter,
        peer,
        &HeaderMap::new(),
        Language::En,
        (None, Some("pending-account".into()), None),
        &[NamedPolicy::IdentityMfaChallenge],
    )
    .await
    .err()
    .ok_or("missing denial")?;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let response = charge(
        &context.limiter,
        None,
        &HeaderMap::new(),
        Language::En,
        (None, None, None),
        &[NamedPolicy::IdentityMfaChallengeSource],
    )
    .await
    .err()
    .ok_or("missing denial")?;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let response = charge(
        &context.limiter,
        peer,
        &HeaderMap::new(),
        Language::En,
        (None, None, None),
        &[NamedPolicy::IdentityMfaChallenge],
    )
    .await
    .err()
    .ok_or("missing denial")?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn mfa_composition_preserves_unrelated_response_policy()
-> Result<(), Box<dyn std::error::Error>> {
    let pool = oteryn_db::lazy_pool("postgres://localhost/unreachable")?;
    let app = Router::new().route("/health", get(|| async { "ok" }));
    let app = compose(
        app,
        pool.clone(),
        Mfa::new(pool.clone(), [7; 32]),
        SessionLayer::new(pool),
        false,
    );
    let response = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/health")
                .body(axum::body::Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().get(header::CACHE_CONTROL).is_none());
    assert!(
        response
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn postgres_password_browser_rotation_releases_account_lock()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let id: uuid::Uuid = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES('password-browser@example.test',$1,'active','en',now()) RETURNING id")
        .bind(oteryn_identity::password::hash("test password")?).fetch_one(&db.pool).await?;
    let app = compose(
        Router::new(),
        db.pool.clone(),
        Mfa::new(db.pool.clone(), [7; 32]),
        SessionLayer::new(db.pool.clone()),
        false,
    );
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/en/login")
                .body(axum::body::Body::empty())?,
        )
        .await?;
    let cookie = response
        .headers()
        .get(header::SET_COOKIE)
        .ok_or("cookie")?
        .to_str()?
        .split(';')
        .next()
        .ok_or("cookie")?
        .to_owned();
    let body = String::from_utf8(
        axum::body::to_bytes(response.into_body(), 32768)
            .await?
            .to_vec(),
    )?;
    let csrf = body
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .and_then(|v| v.split('"').next())
        .ok_or("csrf")?;
    let request = axum::http::Request::builder()
        .method("POST")
        .uri("/en/login")
        .header(header::COOKIE, &cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .extension(ConnectInfo("127.0.0.1:4321".parse::<SocketAddr>()?))
        .body(axum::body::Body::from(format!(
            "_csrf={csrf}&email=password-browser%40example.test&password=test+password"
        )))?;
    let response =
        tokio::time::timeout(std::time::Duration::from_secs(15), app.oneshot(request)).await??;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        response.headers().get(header::LOCATION).ok_or("location")?,
        "/en/"
    );
    let rotated = response
        .headers()
        .get(header::SET_COOKIE)
        .ok_or("rotated cookie")?
        .to_str()?
        .split(';')
        .next()
        .ok_or("rotated cookie")?;
    assert_ne!(rotated, cookie);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id=$1")
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 1);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM security_events WHERE account_id=$1 AND kind='login_succeeded'"
        )
        .bind(id)
        .fetch_one(&db.pool)
        .await?,
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM email_outbox WHERE account_id=$1 AND category='security'"
        )
        .bind(id)
        .fetch_one(&db.pool)
        .await?,
        1
    );
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn postgres_mfa_http_refusal_records_only_the_session_account()
-> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let app = compose(
        Router::new(),
        db.pool.clone(),
        Mfa::new(db.pool.clone(), [7; 32]),
        SessionLayer::new(db.pool.clone()),
        false,
    );
    let post = || {
        axum::http::Request::post("/en/mfa/devices")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
    };
    for _ in 0..3 {
        let response = app
            .clone()
            .oneshot(post().body(axum::body::Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
    let rows = || {
        sqlx::query_scalar::<_, Option<uuid::Uuid>>(
            "SELECT actor FROM audit_log WHERE action='mfa.http_refused'",
        )
        .fetch_all(&db.pool)
    };
    assert!(rows().await?.is_empty());

    // The session is signed in and has valid CSRF, but lacks the MFA grant for device removal.
    let account: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale) VALUES('audit@example.test','unused','active','en') RETURNING id",
    ).fetch_one(&db.pool).await?;
    let cookie = "a".repeat(64);
    let csrf = "b".repeat(64);
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) VALUES(sha256($1::bytea),$2,$3,'test',now()+interval '1 hour',now()+interval '1 day',(SELECT native_security_generation FROM accounts WHERE id=$2))",
    ).bind(cookie.as_bytes()).bind(account).bind(&csrf).execute(&db.pool).await?;
    let response = app
        .oneshot(
            post()
                .header(header::COOKIE, format!("{}={cookie}", session::COOKIE_NAME))
                .extension(ConnectInfo("127.0.0.1:4321".parse::<SocketAddr>()?))
                .body(axum::body::Body::from(format!("_csrf={csrf}")))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let actors = rows().await?;
    assert_eq!(actors.len(), 1, "account-bound MFA HTTP refusal rows");
    assert_eq!(actors[0], Some(account));
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn r9_admin_origin_login_reaches_challenge() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var_os("R9_ADMIN_LOGIN_TEST").is_none() {
        let result = std::process::Command::new(std::env::current_exe()?)
            .args(["r9_admin_origin_login_reaches_challenge", "--nocapture"])
            .env("R9_ADMIN_LOGIN_TEST", "1")
            .env("OTERYN_ACCOUNT_MFA", "true")
            .env("OTERYN_ACCOUNT_LOGIN", "true")
            .env("OTERYN_ACCOUNT_PASSKEYS", "true")
            .env("OTERYN_ADMIN_PANEL", "true")
            .env("OTERYN_ADMIN_HOST", "admin.example.test:443")
            .env("OTERYN_PUBLIC_ORIGIN", "https://portal.example.test")
            .env("OTERYN_MFA_KEY", "07".repeat(32))
            .status()?;
        assert!(result.success());
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let app =
        oteryn_web::register::configured(configured(Router::new(), db.pool.clone(), None).await?);
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let id:uuid::Uuid=sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES('browser@example.test',$1,'active','en',now()) RETURNING id").bind(oteryn_identity::password::hash("test password")?).fetch_one(&db.pool).await?;
    let enrollment = mfa.enroll(id, "test password").await?.ok_or("enrollment")?;
    let secret = totp_rs::Secret::try_from_base32(&enrollment.secret)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let code = totp_rs::Builder::new()
        .with_secret(secret)
        .build()?
        .generate(now)
        .to_string();
    let _codes = mfa
        .confirm(id, "test password", &code)
        .await?
        .ok_or("confirm")?;
    let public = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/en/login")
                .header(header::HOST, "portal.example.test")
                .body(axum::body::Body::empty())?,
        )
        .await?;
    assert_eq!(public.status(), StatusCode::OK);
    let public = axum::body::to_bytes(public.into_body(), 32768).await?;
    assert!(std::str::from_utf8(&public)?.contains("href=\"/en/account/passkeys\""));

    let response = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/login")
                .header(header::HOST, "admin.example.test:443")
                .body(axum::body::Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response
        .headers()
        .get(header::SET_COOKIE)
        .ok_or("cookie")?
        .to_str()?
        .split(';')
        .next()
        .ok_or("cookie")?
        .to_owned();
    let bytes = axum::body::to_bytes(response.into_body(), 32768).await?;
    let body = String::from_utf8(bytes.to_vec())?;
    assert!(!body.contains("/account/passkeys"));
    let csrf = body
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .and_then(|v| v.split('"').next())
        .ok_or("csrf")?;
    let request = |token: &str| -> Result<_, Box<dyn std::error::Error>> {
        Ok(axum::http::Request::builder()
            .method("POST")
            .uri("/login")
            .header(header::HOST, "admin.example.test:443")
            .header(header::COOKIE, &cookie)
            .header(header::ORIGIN, "https://admin.example.test")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .extension(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>()?))
            .body(axum::body::Body::from(format!(
                "_csrf={token}&email=browser%40example.test&password=test+password"
            )))?)
    };
    let mut wrong_host = request(csrf)?;
    wrong_host
        .headers_mut()
        .insert(header::HOST, "portal.example.test".parse()?);
    assert_eq!(
        app.clone().oneshot(wrong_host).await?.status(),
        StatusCode::FORBIDDEN
    );
    let response = app.oneshot(request(csrf)?).await?;
    assert!(
        response.status().is_redirection(),
        "expected challenge redirect, got {}",
        response.status()
    );
    assert!(
        response.headers()["location"]
            .to_str()?
            .contains("/mfa/challenge")
    );
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn authenticated_challenge_routes_redirect_home() -> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let account: uuid::Uuid = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale) VALUES('authenticated@example.test','unused','active','en') RETURNING id")
        .fetch_one(&db.pool).await?;
    let cookie = "c".repeat(64);
    let csrf = "d".repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) VALUES(sha256($1::bytea),$2,$3,'test',now()+interval '1 hour',now()+interval '1 day',(SELECT native_security_generation FROM accounts WHERE id=$2))")
        .bind(cookie.as_bytes()).bind(account).bind(&csrf).execute(&db.pool).await?;
    let app = compose(
        Router::new(),
        db.pool.clone(),
        Mfa::new(db.pool.clone(), [7; 32]),
        SessionLayer::new(db.pool.clone()),
        false,
    );
    for (method, path) in [("GET", "challenge"), ("POST", "challenge")] {
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method(method)
                    .uri(format!("/en/mfa/{path}"))
                    .header(header::COOKIE, format!("{}={cookie}", session::COOKIE_NAME))
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .extension(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>()?))
                    .body(axum::body::Body::from(format!("_csrf={csrf}")))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(response.headers()[header::LOCATION], "/en/");
    }
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn postgres_signed_out_recovery_disables_mfa_without_changing_password()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let pool = &db.pool;
    let email = "recover-mfa@example.test";
    let password = "test password";
    let hash = oteryn_identity::password::hash(password)?;
    let id: uuid::Uuid = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'active','en',now()) RETURNING id")
        .bind(email).bind(&hash).fetch_one(pool).await?;
    let mfa = Mfa::new(pool.clone(), [7; 32]);
    let enrollment = mfa.enroll(id, password).await?.ok_or("enrollment")?;
    let secret = totp_rs::Secret::try_from_base32(&enrollment.secret)?;
    let code = totp_rs::Builder::new()
        .with_secret(secret)
        .build()?
        .generate_current()
        .to_string();
    mfa.confirm(id, password, &code)
        .await?
        .ok_or("confirmation")?;
    let mut keys = oteryn_identity::recovery_key::RecoveryKeys::new(pool.clone());
    keys.enabled = oteryn_identity::recovery_key::Enabled(true);
    let key = keys.generate(id, password).await?;
    keys.confirm(id, password, &key).await?;
    let pending = mfa
        .begin_login(&Credentials {
            email: email.into(),
            password: password.into(),
        })
        .await?
        .ok_or("pending challenge")?;
    sqlx::query("INSERT INTO oauth_authorization_codes(code_hash,account_id,client_id,redirect_uri,challenge,credential_hash) VALUES($1,$2,'test','https://example.test/callback','test',$1)")
        .bind(id.as_bytes().repeat(2)).bind(id).execute(pool).await?;

    let mut layer = SessionLayer::new(pool.clone());
    layer.csrf.trusted_origins = vec!["https://portal.example.test".into()];
    let app = compose(Router::new(), pool.clone(), mfa.clone(), layer, false);
    let path = "/en/mfa/disable";
    let off = app
        .clone()
        .oneshot(axum::http::Request::get(path).body(axum::body::Body::empty())?)
        .await?;
    assert_eq!(off.status(), StatusCode::NOT_FOUND);
    let off_post = app
        .clone()
        .oneshot(axum::http::Request::post(path).body(axum::body::Body::empty())?)
        .await?;
    assert_eq!(off_post.status(), StatusCode::NOT_FOUND);
    let flags = oteryn_identity::recovery_key::FeatureFlags::from([
        oteryn_identity::recovery_key::FEATURE.into(),
    ]);
    let app = app.layer(Extension(flags));
    let response = app
        .clone()
        .oneshot(axum::http::Request::get(path).body(axum::body::Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CACHE_CONTROL],
        "no-store, private"
    );
    let cookie = response.headers()[header::SET_COOKIE]
        .to_str()?
        .split(';')
        .next()
        .ok_or("cookie")?
        .to_owned();
    let html = String::from_utf8(
        axum::body::to_bytes(response.into_body(), 32768)
            .await?
            .to_vec(),
    )?;
    let csrf = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .and_then(|v| v.split('"').next())
        .ok_or("csrf")?;
    let submit = |raw: &str, token: &str| -> Result<_, Box<dyn std::error::Error>> {
        let form = serde_urlencoded::to_string([
            ("_csrf", token),
            ("email", email),
            ("recovery_key", raw),
        ])?;
        Ok(axum::http::Request::post(path)
            .header(header::COOKIE, &cookie)
            .header(header::ORIGIN, "https://portal.example.test")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .extension(ConnectInfo("192.0.2.41:1234".parse::<SocketAddr>()?))
            .body(axum::body::Body::from(form))?)
    };
    let state = || {
        sqlx::query_as::<_, (bool, bool, bool)>(
            "SELECT password_hash=$2, login_mfa_required, used_at IS NOT NULL
             FROM accounts JOIN account_recovery_keys ON account_id=id WHERE id=$1",
        )
        .bind(id)
        .bind(&hash)
        .fetch_one(pool)
    };
    assert_eq!(
        app.clone().oneshot(submit(&key, "bad")?).await?.status(),
        StatusCode::FORBIDDEN
    );
    let wrong = app.clone().oneshot(submit("wrong", csrf)?).await?;
    assert_eq!(wrong.headers()[header::LOCATION], path);
    assert_eq!(state().await?, (true, true, false));
    sqlx::query("ALTER TABLE audit_log ADD CONSTRAINT reject_mfa_recovery CHECK (action <> 'mfa.disabled_by_recovery')")
        .execute(pool).await?;
    let failed = app.clone().oneshot(submit(&key, csrf)?).await?;
    assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(state().await?, (true, true, false));
    assert!(mfa.pending_account(&pending.token).await?.is_some());
    sqlx::query("ALTER TABLE audit_log DROP CONSTRAINT reject_mfa_recovery")
        .execute(pool)
        .await?;
    let session = oteryn_db::test_support::authority_session_fixture(pool, id).await?;
    let success = oteryn_db::test_support::contend_authority_writer(
        &db.observer,
        &session,
        app.clone().oneshot(submit(&key, csrf)?),
    )
    .await??;
    assert_eq!(success.status(), StatusCode::FOUND);
    assert_eq!(success.headers()[header::LOCATION], "/en/login");
    assert_eq!(state().await?, (true, false, true));
    assert!(!mfa.enrolled(id).await?);
    assert!(mfa.pending_account(&pending.token).await?.is_none());
    let code_revoked: bool = sqlx::query_scalar(
        "SELECT revoked_at IS NOT NULL FROM oauth_authorization_codes WHERE account_id=$1",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    assert!(code_revoked);
    assert!(
        mfa.password_session(Credentials {
            email: email.into(),
            password: password.into()
        })
        .await?
        .is_some()
    );
    // Even if MFA is enrolled again, the same proof cannot disable it.
    let enrollment = mfa.enroll(id, password).await?.ok_or("new enrollment")?;
    let secret = totp_rs::Secret::try_from_base32(&enrollment.secret)?;
    let code = totp_rs::Builder::new()
        .with_secret(secret)
        .build()?
        .generate_current()
        .to_string();
    mfa.confirm(id, password, &code)
        .await?
        .ok_or("new confirmation")?;
    let replay = app.oneshot(submit(&key, csrf)?).await?;
    assert_eq!(replay.headers()[header::LOCATION], path);
    assert!(mfa.enrolled(id).await?);
    db.close().await?;
    Ok(())
}

/// OTERYN_NATIVE_LOGIN_CHALLENGE_V1: the MFA sign-in adapter, which serves the
/// public login routes when MFA is configured, feeds the same counters as the
/// password adapter. The policy is read from the environment, so the flow runs
/// in a child process that carries it.
#[test]
fn postgres_mfa_login_feeds_the_native_challenge_counters() -> Result<(), Box<dyn std::error::Error>>
{
    const CHILD: &str = "PORTAL_MFA_NATIVE_CHALLENGE_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return Ok(());
    }
    if std::env::var_os("PORTAL_TEST_DATABASE_URL").is_none() {
        eprintln!(
            "SKIPPED MFA native challenge PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset"
        );
        return Ok(());
    }
    let output = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "mfa_http::tests::mfa_login_native_challenge_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD, "1")
        .env("OTERYN_ACCOUNT_LOGIN", "true")
        .env("OTERYN_PUBLIC_ORIGIN", "https://portal.example.test")
        .env("PORTAL_NATIVE_LOGIN_CHALLENGE", r#"{"enabled":true}"#)
        .env(
            "PORTAL_NATIVE_LOGIN_CHALLENGE_KEYS",
            "k1=CQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQk",
        )
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}\n{stderr}");
    assert!(stdout.contains("1 passed"), "{stdout}\n{stderr}");
    assert!(!stderr.contains("SKIPPED"), "{stderr}");
    Ok(())
}
#[tokio::test]
async fn mfa_login_native_challenge_child() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var_os("PORTAL_MFA_NATIVE_CHALLENGE_CHILD").is_none() {
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let id:uuid::Uuid=sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES('counted@example.test',$1,'active','en',now()) RETURNING id").bind(oteryn_identity::password::hash("test password")?).fetch_one(&db.pool).await?;
    let enrollment = mfa.enroll(id, "test password").await?.ok_or("enrollment")?;
    let secret = totp_rs::Secret::try_from_base32(&enrollment.secret)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let code = totp_rs::Builder::new()
        .with_secret(secret)
        .build()?
        .generate(now)
        .to_string();
    mfa.confirm(id, "test password", &code)
        .await?
        .ok_or("confirm")?;
    let mut layer = SessionLayer::new(db.pool.clone());
    layer.csrf.trusted_origins = vec!["https://portal.example.test".into()];
    let app = compose(Router::new(), db.pool.clone(), mfa.clone(), layer, false);
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/en/login")
                .body(axum::body::Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response
        .headers()
        .get(header::SET_COOKIE)
        .ok_or("cookie")?
        .to_str()?
        .split(';')
        .next()
        .ok_or("cookie")?
        .to_owned();
    let body = String::from_utf8(
        axum::body::to_bytes(response.into_body(), 32768)
            .await?
            .to_vec(),
    )?;
    let csrf = body
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .and_then(|v| v.split('"').next())
        .ok_or("csrf")?
        .to_owned();
    let login = |password: &str| -> Result<_, Box<dyn std::error::Error>> {
        Ok(axum::http::Request::builder()
            .method("POST")
            .uri("/en/login")
            .header(header::COOKIE, &cookie)
            .header(header::ORIGIN, "https://portal.example.test")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .extension(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>()?))
            .body(axum::body::Body::from(format!(
                "_csrf={csrf}&email=counted%40example.test&password={password}"
            )))?)
    };
    let counts = || {
        sqlx::query_as::<_, (String, i64)>(
            "SELECT kind, sum(hits)::bigint FROM native_login_challenge_counters GROUP BY kind ORDER BY kind",
        )
        .fetch_all(&db.pool)
    };
    let refused = app.clone().oneshot(login("wrong+password")?).await?;
    assert_eq!(refused.status(), StatusCode::FOUND);
    assert_eq!(
        counts().await?,
        vec![
            ("identity_failure".to_owned(), 1),
            ("source_attempt".to_owned(), 1)
        ]
    );
    // The right password (second factor pending) is an attempt, not a failure.
    let accepted = app.clone().oneshot(login("test+password")?).await?;
    assert!(
        accepted.headers()["location"]
            .to_str()?
            .contains("/mfa/challenge")
    );
    assert_eq!(
        counts().await?,
        vec![
            ("identity_failure".to_owned(), 1),
            ("source_attempt".to_owned(), 2)
        ]
    );
    let plain = crate::login_http::configured_router(db.pool.clone());
    let mut observed = Vec::new();
    for adapter in [app, plain] {
        let response = adapter
            .clone()
            .oneshot(axum::http::Request::get("/en/login").body(axum::body::Body::empty())?)
            .await?;
        let cookie = response.headers()[header::SET_COOKIE]
            .to_str()?
            .split(';')
            .next()
            .ok_or("cookie")?
            .to_owned();
        let html = String::from_utf8(
            axum::body::to_bytes(response.into_body(), 32768)
                .await?
                .to_vec(),
        )?;
        let csrf = html
            .split("name=\"_csrf\" value=\"")
            .nth(1)
            .and_then(|v| v.split('"').next())
            .ok_or("csrf")?;
        for fields in ["email=counted%40example.test", "email=bad&password="] {
            let before = counts().await?;
            let response = adapter
                .clone()
                .oneshot(
                    axum::http::Request::post("/en/login")
                        .header(header::COOKIE, &cookie)
                        .header(header::ORIGIN, "https://portal.example.test")
                        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .extension(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>()?))
                        .body(axum::body::Body::from(format!("_csrf={csrf}&{fields}")))?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::FOUND);
            let after = counts().await?;
            observed.push((after[0].1 - before[0].1, after[1].1 - before[1].1));
        }
    }
    assert_eq!(
        observed,
        vec![(0, 1); 4],
        "each malformed form charges the source only"
    );
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn postgres_mfa_native_device_revocation_expires_only_the_owners_family_tickets()
-> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let owner_cookie = "a".repeat(64);
    let other_cookie = "b".repeat(64);
    let csrf = "c".repeat(64);
    for (email, cookie) in [
        ("owner@example.test", &owner_cookie),
        ("other@example.test", &other_cookie),
    ] {
        sqlx::query(
            "WITH account AS (
                 INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
                 VALUES($1,'fixture','active','en',now()) RETURNING id,native_security_generation
             )
             INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,
                                      idle_expires_at,absolute_expires_at,sudo_until,authorization_generation)
             SELECT sha256($2::bytea),id,$3,'test',now()+interval '1 hour',
                    now()+interval '1 day',now()+interval '10 minutes',native_security_generation FROM account",
        )
        .bind(email)
        .bind(cookie.as_bytes())
        .bind(&csrf)
        .execute(pool)
        .await?;
    }
    let family = uuid::Uuid::now_v7();
    let sibling = uuid::Uuid::now_v7();
    for (id, hash) in [(family, [1u8; 32]), (sibling, [2u8; 32])] {
        sqlx::query(
            "WITH device AS (
                 INSERT INTO device_sessions(id,account_id,client_id,enrollment_token_id,
                     game_generation,native_generation,absolute_expires_at,idle_expires_at)
                 SELECT $1,id,uuidv7(),uuidv7()::text,game_auth_generation,native_security_generation,
                        extract(epoch FROM now()+interval '1 day')::bigint,
                        extract(epoch FROM now()+interval '1 hour')::bigint
                 FROM accounts WHERE email='owner@example.test'
                 RETURNING id,account_id,game_generation,native_generation
             )
             INSERT INTO game_login_tickets(ticket_hash,account_id,game_generation,native_generation,
                                            audience,expires_at,device_family_id)
             SELECT $2,account_id,game_generation::text,native_generation::text,
                    'oteryn-native-game-gateway',now()+interval '10 minutes',id FROM device",
        )
        .bind(id)
        .bind(&hash[..])
        .execute(pool)
        .await?;
    }

    let app = compose(
        Router::new(),
        pool.clone(),
        Mfa::new(pool.clone(), [7; 32]),
        SessionLayer::new(pool.clone()),
        true,
    );
    let source = "192.0.2.81:1234".parse::<SocketAddr>()?;
    let post = |cookie: &str| {
        axum::http::Request::post("/en/mfa/native-devices")
            .header(header::COOKIE, format!("{}={cookie}", session::COOKIE_NAME))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .extension(ConnectInfo(source))
            .body(axum::body::Body::from(format!(
                "_csrf={csrf}&family={family}"
            )))
    };
    let state = |id| {
        sqlx::query_as::<_, (bool, bool, bool)>(
            "SELECT d.revoked_at IS NOT NULL, t.used_at IS NULL, t.expires_at>clock_timestamp()
             FROM device_sessions d JOIN game_login_tickets t ON t.device_family_id=d.id
             WHERE d.id=$1",
        )
        .bind(id)
        .fetch_one(pool)
    };

    let response = app.clone().oneshot(post(&other_cookie)?).await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(state(family).await?, (false, true, true));

    let response = app.oneshot(post(&owner_cookie)?).await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(response.headers()[header::LOCATION], "/en/mfa");
    assert!(response.headers().contains_key(header::SET_COOKIE));
    let revoked = state(family).await?;
    assert!(revoked.0, "the owner's family should be revoked");
    assert!(revoked.1, "revocation should leave the ticket unused");
    assert!(
        !revoked.2,
        "the revoked family's unused ticket should expire"
    );
    assert_eq!(state(sibling).await?, (false, true, true));

    db.close().await
}

#[tokio::test]
async fn enrollment_renders_recovery_codes_after_transactional_session_revocation()
-> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let id: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES('enrollment@example.test',$1,'active','en',now()) RETURNING id",
    )
    .bind(oteryn_identity::password::hash("test password")?)
    .fetch_one(&db.pool)
    .await?;
    let enrollment = mfa.enroll(id, "test password").await?.ok_or("enrollment")?;
    let secret = totp_rs::Secret::try_from_base32(&enrollment.secret)?;
    let code = totp_rs::Builder::new()
        .with_secret(secret)
        .build()?
        .generate_current()
        .to_string();
    let cookie = "a".repeat(64);
    let csrf = "b".repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation) VALUES(sha256($1::bytea),$2,$3,'test',now()+interval '1 hour',now()+interval '2 hours',(SELECT native_security_generation FROM accounts WHERE id=$2))")
        .bind(cookie.as_bytes()).bind(id).bind(&csrf).execute(&db.pool).await?;
    sqlx::raw_sql(
        "CREATE FUNCTION refuse_redundant_session_delete() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             IF current_query() LIKE 'DELETE FROM web_sessions WHERE session_id=%' THEN
                 RAISE EXCEPTION 'session already revoked in enrollment';
             END IF;
             RETURN NULL;
         END $$;
         CREATE TRIGGER refuse_redundant_session_delete BEFORE DELETE ON web_sessions
         FOR EACH STATEMENT EXECUTE FUNCTION refuse_redundant_session_delete()",
    )
    .execute(&db.pool)
    .await?;
    let app = compose(
        Router::new(),
        db.pool.clone(),
        mfa.clone(),
        SessionLayer::new(db.pool.clone()),
        false,
    );
    let attempt = |password: &str, code: &str| -> Result<_, Box<dyn std::error::Error>> {
        let mut request = axum::http::Request::post("/en/mfa/confirm")
            .header(header::COOKIE, format!("{}={cookie}", session::COOKIE_NAME))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(axum::body::Body::from(format!(
                "_csrf={csrf}&password={password}&code={code}"
            )))?;
        request
            .extensions_mut()
            .insert(ConnectInfo("192.0.2.81:1234".parse::<SocketAddr>()?));
        Ok(request)
    };
    for (password, code) in [("wrong", code.as_str()), ("test+password", "bad")] {
        assert_eq!(
            app.clone()
                .oneshot(attempt(password, code)?)
                .await?
                .status(),
            StatusCode::FOUND
        );
        assert!(!mfa.enrolled(id).await?);
    }
    let response = app.oneshot(attempt("test+password", &code)?).await?;
    assert!(mfa.enrolled(id).await?);
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!response.headers().contains_key(header::SET_COOKIE));
    let html = String::from_utf8(
        axum::body::to_bytes(response.into_body(), 100_000)
            .await?
            .to_vec(),
    )?;
    assert_eq!(html.matches("<textarea").count(), 8);
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT FROM web_sessions WHERE account_id=$1)"
        )
        .bind(id)
        .fetch_one(&db.pool)
        .await?
    );
    db.close().await
}

#[tokio::test]
async fn mfa_login_displays_recovery_confirmation_once() -> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let app = compose(
        Router::new(),
        db.pool.clone(),
        mfa,
        SessionLayer::new(db.pool.clone()),
        false,
    );
    let cookie = "a".repeat(64);
    sqlx::query(r#"INSERT INTO web_sessions(id_hash,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,data)
        VALUES(sha256($1::bytea),repeat('b',64),'test',now()+interval '1 hour',now()+interval '2 hours','{"identity.recovery_key_flash":"recovered"}')"#)
        .bind(cookie.as_bytes()).execute(&db.pool).await?;
    for expected in [true, false] {
        let page = app
            .clone()
            .oneshot(
                axum::http::Request::get("/pl/login")
                    .header(header::COOKIE, format!("{}={cookie}", session::COOKIE_NAME))
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(page.status(), StatusCode::OK);
        let html = String::from_utf8(
            axum::body::to_bytes(page.into_body(), 100_000)
                .await?
                .to_vec(),
        )?;
        assert_eq!(html.contains("Konto zostało odzyskane."), expected);
        assert!(html.contains("name=\"password\""));
    }
    db.close().await
}

#[tokio::test]
async fn r2_mfa_rollback_refuses_to_strand_enrolled_accounts()
-> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    assert!(!mfa_required(&db.pool, true, false).await?);
    sqlx::query("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at,login_mfa_required)
                  VALUES('rollback-mfa@example.test','unused','active','en',now(),true)")
        .execute(&db.pool).await?;
    assert!(mfa_required(&db.pool, true, false).await.is_err());
    assert!(mfa_required(&db.pool, true, true).await?);
    assert!(!mfa_required(&db.pool, false, false).await?);
    db.close().await
}

#[tokio::test]
async fn r3_mfa_rollback_ignores_only_closed_accounts() -> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    sqlx::query(
        "INSERT INTO accounts(email,password_hash,status,locale,login_mfa_required)
         VALUES('closed-mfa@example.test','!closed','closed','en',true)",
    )
    .execute(&db.pool)
    .await?;
    assert!(!mfa_required(&db.pool, true, false).await?);
    sqlx::query(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at,login_mfa_required)
         VALUES('suspended-mfa@example.test','unused','suspended','en',now(),true)",
    )
    .execute(&db.pool)
    .await?;
    assert!(matches!(
        mfa_required(&db.pool, true, false).await,
        Err(sqlx::Error::Protocol(_))
    ));
    db.close().await
}

#[tokio::test]
async fn native_step_up_requires_the_owners_fresh_mfa_and_preserves_checkout()
-> Result<(), Box<dyn std::error::Error>> {
    use axum::{body::Body, http::Request};

    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let owner: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES('native-step-up@example.test',$1,'active','en',now()) RETURNING id",
    )
    .bind(oteryn_identity::password::hash("test password")?)
    .fetch_one(&db.pool)
    .await?;
    let enrollment = mfa
        .enroll(owner, "test password")
        .await?
        .ok_or("enrollment")?;
    let secret = totp_rs::Secret::try_from_base32(&enrollment.secret)?;
    let totp = totp_rs::Builder::new().with_secret(secret).build()?;
    let now = oteryn_db::test_support::unix_seconds_early_in_totp_step().await;
    let code = totp.generate(now - 30).to_string();
    let codes = mfa
        .confirm(owner, "test password", &code)
        .await?
        .ok_or("confirm")?;
    let challenge = mfa
        .begin_login(&Credentials {
            email: "native-step-up@example.test".into(),
            password: "test password".into(),
        })
        .await?
        .ok_or("device challenge")?;
    let trusted = mfa
        .complete(
            &challenge.token,
            codes.first().ok_or("recovery code")?,
            true,
        )
        .await?
        .ok_or("device grant")?
        .trusted
        .ok_or("trusted device")?;
    let app = compose(
        Router::new(),
        db.pool.clone(),
        mfa,
        SessionLayer::new(db.pool.clone()),
        true,
    )
    .layer(Extension(CheckoutAvailability(true)));
    let raw = "a".repeat(64);
    let csrf = "b".repeat(64);
    let selected = uuid::Uuid::now_v7();
    let target = "/oauth/authorize?state=step-up";
    let checkout = oteryn_payments::coin::checkout_path(uuid::Uuid::now_v7());
    let data = serde_json::json!({"oauth_return": checkout,
        "native_login_attempts": [{"id": selected, "target": target, "step_up": owner}]});
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,data,authorization_generation)
        SELECT sha256(convert_to($1,'UTF8')),id,$3,'native login test',now()+interval '1 hour',now()+interval '2 hours',$4,native_security_generation
        FROM accounts WHERE id=$2")
        .bind(&raw).bind(owner).bind(&csrf).bind(data).execute(&db.pool).await?;
    let cookie = format!("{}={raw}; {TRUSTED}={trusted}", session::COOKIE_NAME);
    let login = format!("/en/login?native_login={selected}");
    let form = app
        .clone()
        .oneshot(
            Request::get(&login)
                .header(header::COOKIE, &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(form.status(), StatusCode::OK);
    let peer = ConnectInfo("192.0.2.81:1234".parse::<SocketAddr>()?);
    let password = |csrf: &str, password: &str| -> Result<_, Box<dyn std::error::Error>> {
        Ok(Request::post(&login)
            .header(header::COOKIE, &cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .extension(peer)
            .body(Body::from(serde_urlencoded::to_string([
                ("_csrf", csrf),
                ("email", "native-step-up@example.test"),
                ("password", password),
            ])?))?)
    };
    let refused = app
        .clone()
        .oneshot(password("wrong", "test password")?)
        .await?;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let refused = app.clone().oneshot(password(&csrf, "wrong")?).await?;
    assert_eq!(refused.headers()[header::LOCATION], login);
    // Hold the ingress fence used by replay readers. Rotation must wait here
    // while the reader is still free to lock the authenticated session.
    let mut reader = db.observer.begin().await?;
    sqlx::query(
        "SELECT pg_advisory_xact_lock_shared(hashtextextended('admin-control-ownership',0))",
    )
    .execute(&mut *reader)
    .await?;
    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended('admin-control-http',0))")
        .execute(&mut *reader)
        .await?;
    let reader_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *reader)
        .await?;
    let mut rotation = Box::pin(app.clone().oneshot(password(&csrf, "test password")?));
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            tokio::select! {
                result = &mut rotation => {
                    let Ok(response) = result;
                    return Err(sqlx::Error::Protocol(format!(
                        "step-up finished before ingress was released: {}", response.status()
                    )));
                }
                _ = tokio::time::sleep(std::time::Duration::from_millis(5)) => {}
            }
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_locks waiting JOIN pg_locks held
                 USING (locktype, database, classid, objid, objsubid)
                 WHERE held.pid=$1 AND held.granted AND NOT waiting.granted
                   AND waiting.mode='ExclusiveLock' AND waiting.locktype='advisory')",
            )
            .bind(reader_pid)
            .fetch_one(&mut *reader)
            .await?;
            if blocked {
                break Ok::<_, sqlx::Error>(());
            }
        }
    })
    .await??;
    sqlx::query("SELECT session_id FROM web_sessions WHERE account_id=$1 FOR UPDATE NOWAIT")
        .bind(owner)
        .fetch_one(&mut *reader)
        .await?;
    reader.commit().await?;
    let challenge = rotation.await?;
    assert_eq!(
        challenge.headers()[header::LOCATION],
        login.replacen("/login", "/mfa/challenge", 1).as_str()
    );
    let staged: (Option<uuid::Uuid>, String, String) =
        sqlx::query_as("SELECT account_id, csrf_token, data->>'oauth_return' FROM web_sessions")
            .fetch_one(&db.pool)
            .await?;
    assert!(staged.0.is_none());
    assert_eq!(staged.2, checkout);
    let challenge_cookie = challenge.headers()[header::SET_COOKIE]
        .to_str()?
        .split(';')
        .next()
        .ok_or("challenge cookie")?;
    let page = app
        .clone()
        .oneshot(
            Request::get("/en/mfa/challenge")
                .header(header::COOKIE, challenge_cookie)
                .body(Body::empty())?,
        )
        .await?;
    let html = String::from_utf8(
        axum::body::to_bytes(page.into_body(), 65536)
            .await?
            .to_vec(),
    )?;
    assert!(html.contains("pattern=\"[0-9]{6}\""));
    assert!(!html.contains("name=\"remember\""));
    assert!(!html.contains("/mfa/email"));
    let email = app
        .clone()
        .oneshot(
            Request::post("/en/mfa/email")
                .header(header::COOKIE, challenge_cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .extension(peer)
                .body(Body::from(serde_urlencoded::to_string([(
                    "_csrf", &staged.1,
                )])?))?,
        )
        .await?;
    assert_eq!(email.status(), StatusCode::NOT_FOUND);
    let submit_code = |code: &str| -> Result<_, Box<dyn std::error::Error>> {
        Ok(Request::post("/en/mfa/challenge")
            .header(header::COOKIE, challenge_cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .extension(peer)
            .body(Body::from(serde_urlencoded::to_string([
                ("_csrf", staged.1.as_str()),
                ("code", code),
                ("remember", "yes"),
            ])?))?)
    };
    let refused = app
        .clone()
        .oneshot(submit_code(codes.get(1).ok_or("second recovery code")?)?)
        .await?;
    assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let html = axum::body::to_bytes(refused.into_body(), 65536).await?;
    assert!(std::str::from_utf8(&html)?.contains("aria-invalid=\"true\""));
    let complete = app
        .clone()
        .oneshot(submit_code(&totp.generate_current().to_string())?)
        .await?;
    assert_eq!(complete.headers()[header::LOCATION], target);
    assert!(
        !complete
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .any(|value| value.to_str().is_ok_and(|value| value.starts_with(TRUSTED)))
    );
    let audit: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE actor=$1 AND action='mfa.step_up.totp'",
    )
    .bind(owner)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(audit, 1);
    let authenticated = complete.headers()[header::SET_COOKIE]
        .to_str()?
        .split(';')
        .next()
        .ok_or("signed-in cookie")?;
    let wallet = app
        .oneshot(
            Request::get("/en/login")
                .header(header::COOKIE, authenticated)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(wallet.headers()[header::LOCATION], checkout);
    db.close().await
}

type OAuthTestResult = Result<(), Box<dyn std::error::Error>>;
const OAUTH_CHILD: &str = "PORTAL_TEST_OAUTH_BROWSER_CHILD";
const OAUTH_CALLBACK: &str = "http://127.0.0.1:43210/callback";
const OAUTH_PASSWORD: &str = "test password";
const OAUTH_EMAIL: &str = "oauth-browser@example.test";

fn oauth_test_child(test: &str) -> OAuthTestResult {
    let binary = std::env::current_exe()?;
    let output = std::process::Command::new(binary)
        .args([
            "--exact",
            &format!("mfa_http::tests::{test}"),
            "--nocapture",
        ])
        .env(OAUTH_CHILD, test)
        .env("OTERYN_ACCOUNT_LOGIN", "true")
        .env("OTERYN_ACCOUNT_MFA", "true")
        .env("OTERYN_MFA_KEY", "07".repeat(32))
        .env("OTERYN_ENV", "testing")
        .env("PORTAL_GAME_TICKETS_ENABLED", "true")
        .env("OTERYN_PUBLIC_ORIGIN", "https://portal.example.test")
        .env(
            "PORTAL_OAUTH_CONFIG",
            serde_json::json!({
                "enabled": true,
                "clients": [{"client_id": "native-test", "redirect_uris": [OAUTH_CALLBACK]}]
            })
            .to_string(),
        )
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{stderr}"
    );
    Ok(())
}

fn oauth_query_for(state: &str) -> Result<String, serde_urlencoded::ser::Error> {
    serde_urlencoded::to_string([
        ("response_type", "code"),
        ("client_id", "native-test"),
        ("redirect_uri", OAUTH_CALLBACK),
        ("scope", "game:ticket"),
        ("state", state),
        (
            "code_challenge",
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM",
        ),
        ("code_challenge_method", "S256"),
    ])
}
fn oauth_request(
    method: &str,
    path: &str,
    cookie: &str,
    body: String,
) -> Result<axum::http::Request<axum::body::Body>, axum::http::Error> {
    let mut request = axum::http::Request::builder()
        .method(method)
        .uri(path)
        .header(header::ACCEPT_LANGUAGE, "en")
        .header(header::ORIGIN, "https://portal.example.test")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .extension(ConnectInfo(SocketAddr::from(([192, 0, 2, 1], 8080))));
    if !cookie.is_empty() {
        request = request.header(header::COOKIE, cookie);
    }
    request.body(axum::body::Body::from(body))
}
fn oauth_cookie(response: &Response) -> Result<&str, Box<dyn std::error::Error>> {
    Ok(response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .rfind(|value| value.starts_with("__Host-oteryn_session=") && !value.contains("Max-Age=0"))
        .ok_or("session cookie")?
        .split(';')
        .next()
        .ok_or("cookie pair")?)
}

async fn oauth_form(response: Response) -> Result<(String, String), Box<dyn std::error::Error>> {
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(
        axum::body::to_bytes(response.into_body(), 65536)
            .await?
            .to_vec(),
    )?;
    let field = |prefix| {
        html.split_once(prefix)
            .and_then(|(_, rest)| rest.split('"').next())
    };
    let action = field("method=\"post\" action=\"").ok_or("form action")?;
    let csrf = field("name=\"_csrf\" value=\"").ok_or("CSRF field")?;
    Ok((action.into(), csrf.into()))
}

async fn oauth_account(db: &database::Database) -> Result<uuid::Uuid, Box<dyn std::error::Error>> {
    Ok(sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'active','en',now()) RETURNING id")
        .bind(OAUTH_EMAIL).bind(oteryn_identity::password::hash(OAUTH_PASSWORD)?).fetch_one(&db.pool).await?)
}

fn oauth_browser(db: &database::Database) -> Router {
    oteryn_web::router(
        oteryn_web::AppState {
            db: db.pool.clone(),
        },
        "static",
    )
    .merge(crate::login_http::configured_router(db.pool.clone()))
}

#[tokio::test]
async fn oauth_tabs_resume_their_own_authorize_attempt() -> OAuthTestResult {
    let name = "oauth_tabs_resume_their_own_authorize_attempt";
    if std::env::var(OAUTH_CHILD).as_deref() != Ok(name) {
        return oauth_test_child(name);
    }
    let db = database::Database::open()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL is required")?;
    oauth_account(&db).await?;
    let app = oauth_browser(&db);
    let first = format!(
        "/oauth/authorize?{}",
        oauth_query_for("state-from-first-browser-tab")?
    );
    let second = format!(
        "/oauth/authorize?{}",
        oauth_query_for("state-from-second-browser-tab")?
    );
    let r = app
        .clone()
        .oneshot(oauth_request("GET", &first, "", String::new())?)
        .await?;
    assert_eq!(r.status(), StatusCode::SEE_OTHER);
    let guest = oauth_cookie(&r)?.to_owned();
    let login_first = r.headers()[header::LOCATION].to_str()?.to_owned();
    let r = app
        .clone()
        .oneshot(oauth_request("GET", &second, &guest, String::new())?)
        .await?;
    assert_eq!(r.status(), StatusCode::SEE_OTHER);
    let login_second = r.headers()[header::LOCATION].to_str()?.to_owned();
    let r = app
        .clone()
        .oneshot(oauth_request(
            "GET",
            "/oauth/authorize?unrecognized=1",
            &guest,
            String::new(),
        )?)
        .await?;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert!(!r.headers().contains_key(header::LOCATION));

    let (action, csrf) = oauth_form(
        app.clone()
            .oneshot(oauth_request("GET", &login_first, &guest, String::new())?)
            .await?,
    )
    .await?;
    assert_eq!(action, login_first);
    let bad = app
        .clone()
        .oneshot(oauth_request(
            "POST",
            &action,
            &guest,
            format!("_csrf={csrf}&email={OAUTH_EMAIL}&password=bad"),
        )?)
        .await?;
    assert_eq!(bad.status(), StatusCode::FOUND);
    assert_eq!(bad.headers()[header::LOCATION], login_first);
    let good = app
        .clone()
        .oneshot(oauth_request(
            "POST",
            &action,
            &guest,
            format!("_csrf={csrf}&email={OAUTH_EMAIL}&password=test+password"),
        )?)
        .await?;
    assert_eq!(good.status(), StatusCode::FOUND);
    assert_eq!(good.headers()[header::LOCATION], first);
    let signed_in = oauth_cookie(&good)?;
    let other = app
        .clone()
        .oneshot(oauth_request(
            "GET",
            &login_second,
            signed_in,
            String::new(),
        )?)
        .await?;
    assert_eq!(other.status(), StatusCode::FOUND);
    assert_eq!(other.headers()[header::LOCATION], second);
    for target in [&first, &second] {
        assert_eq!(
            app.clone()
                .oneshot(oauth_request("GET", target, signed_in, String::new())?)
                .await?
                .status(),
            StatusCode::OK
        );
    }
    let external = app
        .oneshot(oauth_request(
            "GET",
            "/en/login?oauth_return=https%3A%2F%2Felsewhere.example",
            signed_in,
            String::new(),
        )?)
        .await?;
    assert_eq!(external.headers()[header::LOCATION], "/en/");
    db.close().await?;
    Ok(())
}

// Enrollment is the only earlier TOTP proof in these fixtures. The next
// accepted step is therefore available within the verifier's forward skew.
async fn oauth_unused_totp(
    pool: &sqlx::PgPool,
    account: uuid::Uuid,
    totp: &totp_rs::Totp,
) -> Result<String, Box<dyn std::error::Error>> {
    let last: i64 =
        sqlx::query_scalar("SELECT last_step FROM account_mfa_totp WHERE account_id=$1")
            .bind(account)
            .fetch_one(pool)
            .await?;
    let period = totp.step();
    let current = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs()
        / period;
    let step = current.max(u64::try_from(last + 1)?);
    assert!(
        step <= current + 1,
        "OAuth fixture exhausted its unused TOTP steps"
    );
    Ok(totp.generate(step * period).to_string())
}

#[tokio::test]
async fn oauth_signed_in_step_up_returns_to_consent() -> OAuthTestResult {
    let name = "oauth_signed_in_step_up_returns_to_consent";
    if std::env::var(OAUTH_CHILD).as_deref() != Ok(name) {
        return oauth_test_child(name);
    }
    let db = database::Database::open()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL is required")?;
    let id = oauth_account(&db).await?;
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let enrollment = mfa.enroll(id, OAUTH_PASSWORD).await?.ok_or("enrollment")?;
    let secret = totp_rs::Secret::try_from_base32(&enrollment.secret)?;
    let totp = totp_rs::Builder::new().with_secret(secret).build()?;
    let code = totp.generate_current().to_string();
    mfa.confirm(id, OAUTH_PASSWORD, &code)
        .await?
        .ok_or("confirmation")?;
    let app = configured(oauth_browser(&db), db.pool.clone(), None).await?;
    let fields = oauth_query_for("state-from-step-up")?;
    let target = format!("/oauth/authorize?{fields}");
    let guest = app
        .clone()
        .oneshot(oauth_request("GET", &target, "", String::new())?)
        .await?;
    assert_eq!(guest.status(), StatusCode::SEE_OTHER);
    let cookie = oauth_cookie(&guest)?.to_owned();
    let csrf: String = sqlx::query_scalar(
        "UPDATE web_sessions SET account_id=$1,
            authorization_generation=(SELECT native_security_generation FROM accounts WHERE id=$1)
         WHERE account_id IS NULL RETURNING csrf_token",
    )
    .bind(id)
    .fetch_one(&db.pool)
    .await?;
    let approval = format!("{fields}&decision=approve&_csrf={csrf}");
    let mut location = None;
    for (method, path, body) in [
        ("GET", target.as_str(), String::new()),
        ("POST", "/oauth/authorize", approval.clone()),
    ] {
        let r = app
            .clone()
            .oneshot(oauth_request(method, path, &cookie, body)?)
            .await?;
        assert_eq!(r.status(), StatusCode::SEE_OTHER);
        let returned = r.headers()[header::LOCATION].to_str()?.to_owned();
        assert!(returned.starts_with("/en/login?native_login="));
        let proof = r
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .find(|value| value.starts_with("__Host-oteryn_native_"))
            .and_then(|value| value.split(';').next())
            .ok_or("native continuation cookie")?;
        location = Some((returned, format!("{cookie}; {proof}")));
    }
    let (location, continuation) = location.ok_or("step-up URL")?;
    let (action, form_csrf) = oauth_form(
        app.clone()
            .oneshot(oauth_request(
                "GET",
                &location,
                &continuation,
                String::new(),
            )?)
            .await?,
    )
    .await?;
    assert_eq!(action, location);
    assert_eq!(form_csrf, csrf);
    let staged = app
        .clone()
        .oneshot(oauth_request(
            "POST",
            &action,
            &continuation,
            format!("_csrf={csrf}&email={OAUTH_EMAIL}&password=test+password"),
        )?)
        .await?;
    assert!(staged.status().is_redirection());
    let action = staged.headers()[header::LOCATION].to_str()?.to_owned();
    assert_eq!(action, location.replacen("/login", "/mfa/challenge", 1));
    let challenge_cookie = oauth_cookie(&staged)?.to_owned();
    let (_, csrf) = oauth_form(
        app.clone()
            .oneshot(oauth_request(
                "GET",
                &action,
                &challenge_cookie,
                String::new(),
            )?)
            .await?,
    )
    .await?;
    let code = oauth_unused_totp(&db.pool, id, &totp).await?;
    for (body, status) in [
        (format!("code={code}"), StatusCode::FORBIDDEN),
        (
            format!("_csrf={csrf}&code=bad"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let refused = app
            .clone()
            .oneshot(oauth_request("POST", &action, &challenge_cookie, body)?)
            .await?;
        assert_eq!(refused.status(), status);
    }
    let good = app
        .clone()
        .oneshot(oauth_request(
            "POST",
            &action,
            &challenge_cookie,
            format!("_csrf={csrf}&code={code}"),
        )?)
        .await?;
    assert_eq!(good.status(), StatusCode::FOUND);
    assert_eq!(good.headers()[header::LOCATION], target);
    let elevated = oauth_cookie(&good)?;
    assert_ne!(cookie, elevated);
    let elevated_csrf: String =
        sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE account_id=$1")
            .bind(id)
            .fetch_one(&db.pool)
            .await?;
    let replay = app
        .clone()
        .oneshot(oauth_request(
            "POST",
            &action,
            elevated,
            format!("_csrf={elevated_csrf}&code={code}"),
        )?)
        .await?;
    assert_eq!(replay.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        app.clone()
            .oneshot(oauth_request("GET", &target, elevated, String::new())?)
            .await?
            .status(),
        StatusCode::OK
    );
    let superseded = app
        .clone()
        .oneshot(oauth_request("GET", &target, &cookie, String::new())?)
        .await?;
    assert_eq!(superseded.status(), StatusCode::CONFLICT);
    assert_eq!(superseded.headers()[header::CACHE_CONTROL], "no-store");
    assert!(!superseded.headers().contains_key(header::LOCATION));
    assert!(!superseded.headers().contains_key(header::SET_COOKIE));
    let approved = app
        .oneshot(oauth_request(
            "POST",
            "/oauth/authorize",
            elevated,
            format!("{fields}&decision=approve&_csrf={elevated_csrf}"),
        )?)
        .await?;
    assert_eq!(approved.status(), StatusCode::FOUND);
    let callback = approved.headers()[header::LOCATION].to_str()?;
    assert!(callback.starts_with(&format!("{OAUTH_CALLBACK}?code=")));
    assert!(callback.ends_with("&state=state-from-step-up"));
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn oauth_mfa_route_refreshes_grant_and_returns_to_consent() -> OAuthTestResult {
    let name = "oauth_mfa_route_refreshes_grant_and_returns_to_consent";
    if std::env::var(OAUTH_CHILD).as_deref() != Ok(name) {
        return oauth_test_child(name);
    }
    let db = database::Database::open()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL is required")?;
    let account = oauth_account(&db).await?;
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let enrollment = mfa
        .enroll(account, OAUTH_PASSWORD)
        .await?
        .ok_or("enrollment")?;
    let secret = totp_rs::Secret::try_from_base32(&enrollment.secret)?;
    let totp = totp_rs::Builder::new().with_secret(secret).build()?;
    mfa.confirm(
        account,
        OAUTH_PASSWORD,
        &totp.generate_current().to_string(),
    )
    .await?
    .ok_or("confirmation")?;
    let app = configured(oauth_browser(&db), db.pool.clone(), None).await?;
    let fields = oauth_query_for("state-from-legacy-mfa")?;
    let target = format!("/oauth/authorize?{fields}");
    let query = serde_urlencoded::to_string([("oauth_return", &target)])?;
    let route = format!("/en/mfa/oauth?{query}");
    let guest = app
        .clone()
        .oneshot(oauth_request("GET", &route, "", String::new())?)
        .await?;
    assert_eq!(guest.status(), StatusCode::FOUND);
    assert_eq!(
        guest.headers()[header::LOCATION],
        format!("/en/login?{query}")
    );
    let cookie = oauth_cookie(&guest)?;
    let guest_csrf: String = sqlx::query_scalar(
        "UPDATE web_sessions SET account_id=$1,
            authorization_generation=(SELECT native_security_generation FROM accounts WHERE id=$1)
         WHERE account_id IS NULL RETURNING csrf_token",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
    let (action, csrf) = oauth_form(
        app.clone()
            .oneshot(oauth_request("GET", &route, cookie, String::new())?)
            .await?,
    )
    .await?;
    assert_eq!(action, route);
    assert_eq!(csrf, guest_csrf);
    let code = oauth_unused_totp(&db.pool, account, &totp).await?;
    for (body, status) in [
        (format!("code={code}"), StatusCode::FORBIDDEN),
        (
            format!("_csrf={csrf}&code=bad"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let response = app
            .clone()
            .oneshot(oauth_request("POST", &route, cookie, body)?)
            .await?;
        assert_eq!(response.status(), status);
    }
    let elevated = app
        .clone()
        .oneshot(oauth_request(
            "POST",
            &route,
            cookie,
            format!("_csrf={csrf}&code={code}"),
        )?)
        .await?;
    assert_eq!(elevated.status(), StatusCode::FOUND);
    assert_eq!(elevated.headers()[header::LOCATION], target);
    let rotated = oauth_cookie(&elevated)?;
    assert_ne!(rotated, cookie);
    let elevated_csrf: String =
        sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE account_id=$1")
            .bind(account)
            .fetch_one(&db.pool)
            .await?;
    assert_ne!(elevated_csrf, csrf);
    let replay = app
        .clone()
        .oneshot(oauth_request(
            "POST",
            &action,
            rotated,
            format!("_csrf={elevated_csrf}&code={code}"),
        )?)
        .await?;
    assert_eq!(replay.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let superseded = app
        .clone()
        .oneshot(oauth_request("GET", &target, cookie, String::new())?)
        .await?;
    assert_eq!(superseded.status(), StatusCode::CONFLICT);
    assert_eq!(superseded.headers()[header::CACHE_CONTROL], "no-store");
    assert!(!superseded.headers().contains_key(header::LOCATION));
    assert!(!superseded.headers().contains_key(header::SET_COOKIE));
    assert_eq!(
        app.clone()
            .oneshot(oauth_request("GET", &target, rotated, String::new())?)
            .await?
            .status(),
        StatusCode::OK
    );
    let approved = app
        .oneshot(oauth_request(
            "POST",
            "/oauth/authorize",
            rotated,
            format!("{fields}&decision=approve&_csrf={elevated_csrf}"),
        )?)
        .await?;
    assert_eq!(approved.status(), StatusCode::FOUND);
    let callback = approved.headers()[header::LOCATION].to_str()?;
    assert!(callback.starts_with(&format!("{OAUTH_CALLBACK}?code=")));
    assert!(callback.ends_with("&state=state-from-legacy-mfa"));
    db.close().await?;
    Ok(())
}

/// Browser cookie jar for multi-tab flows: later Set-Cookie values replace
/// earlier ones and `Max-Age=0` removes the cookie.
#[derive(Default)]
struct OAuthJar(Vec<(String, String)>);

impl OAuthJar {
    fn apply(&mut self, response: &Response) {
        for value in response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
        {
            let Some((name, rest)) = value.split_once('=') else {
                continue;
            };
            let raw = rest.split(';').next().unwrap_or_default();
            self.0.retain(|(existing, _)| existing != name);
            if !value.contains("Max-Age=0") {
                self.0.push((name.to_owned(), raw.to_owned()));
            }
        }
    }

    fn header(&self) -> String {
        self.0
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

#[tokio::test]
async fn oauth_first_use_tabs_complete_mfa_to_their_own_attempt() -> OAuthTestResult {
    let name = "oauth_first_use_tabs_complete_mfa_to_their_own_attempt";
    if std::env::var(OAUTH_CHILD).as_deref() != Ok(name) {
        return oauth_test_child(name);
    }
    let db = database::Database::open()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL is required")?;
    let account = oauth_account(&db).await?;
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let enrollment = mfa
        .enroll(account, OAUTH_PASSWORD)
        .await?
        .ok_or("enrollment")?;
    let secret = totp_rs::Secret::try_from_base32(&enrollment.secret)?;
    let totp = totp_rs::Builder::new().with_secret(secret).build()?;
    let codes = mfa
        .confirm(
            account,
            OAUTH_PASSWORD,
            &totp.generate_current().to_string(),
        )
        .await?
        .ok_or("confirmation")?;
    let app = configured(oauth_browser(&db), db.pool.clone(), None).await?;
    let states = ["state-from-first-new-tab", "state-from-second-new-tab"];
    let targets = [
        format!("/oauth/authorize?{}", oauth_query_for(states[0])?),
        format!("/oauth/authorize?{}", oauth_query_for(states[1])?),
    ];
    // Both tabs open before the browser holds any session cookie.
    let (first, second) = tokio::try_join!(
        app.clone()
            .oneshot(oauth_request("GET", &targets[0], "", String::new())?),
        app.clone()
            .oneshot(oauth_request("GET", &targets[1], "", String::new())?),
    )?;
    let mut jar = OAuthJar::default();
    let mut logins = Vec::new();
    for response in [first, second] {
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        jar.apply(&response);
        logins.push(response.headers()[header::LOCATION].to_str()?.to_owned());
    }
    // Each tab submits its password before either completes MFA.
    let mut challenges = Vec::new();
    for login in &logins {
        let (action, csrf) = oauth_form(
            app.clone()
                .oneshot(oauth_request("GET", login, &jar.header(), String::new())?)
                .await?,
        )
        .await?;
        assert_eq!(&action, login);
        let staged = app
            .clone()
            .oneshot(oauth_request(
                "POST",
                &action,
                &jar.header(),
                format!("_csrf={csrf}&email={OAUTH_EMAIL}&password=test+password"),
            )?)
            .await?;
        assert_eq!(staged.status(), StatusCode::FOUND);
        jar.apply(&staged);
        challenges.push(staged.headers()[header::LOCATION].to_str()?.to_owned());
    }
    for (index, challenge) in challenges.iter().enumerate() {
        assert_eq!(
            challenge,
            &logins[index].replacen("/login", "/mfa/challenge", 1)
        );
    }
    let malformed = "/en/mfa/challenge?native_login=invalid";
    assert_eq!(
        app.clone()
            .oneshot(oauth_request(
                "GET",
                malformed,
                &jar.header(),
                String::new()
            )?)
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    // The first tab completes the shared browser challenge for its own attempt.
    let (action, csrf) = oauth_form(
        app.clone()
            .oneshot(oauth_request(
                "GET",
                &challenges[0],
                &jar.header(),
                String::new(),
            )?)
            .await?,
    )
    .await?;
    assert_eq!(action, challenges[0]);
    let refused = app
        .clone()
        .oneshot(oauth_request(
            "POST",
            &action,
            &jar.header(),
            format!("_csrf={csrf}&code=bad"),
        )?)
        .await?;
    assert_eq!(refused.status(), StatusCode::FOUND);
    assert_eq!(refused.headers()[header::LOCATION], challenges[0].as_str());
    let complete = app
        .clone()
        .oneshot(oauth_request(
            "POST",
            &action,
            &jar.header(),
            format!("_csrf={csrf}&code={}", codes[0]),
        )?)
        .await?;
    assert_eq!(complete.status(), StatusCode::FOUND);
    assert_eq!(complete.headers()[header::LOCATION], targets[0]);
    jar.apply(&complete);
    // The second tab continues to its own attempt on the signed-in browser.
    let resumed = app
        .clone()
        .oneshot(oauth_request(
            "GET",
            &challenges[1],
            &jar.header(),
            String::new(),
        )?)
        .await?;
    assert_eq!(resumed.status(), StatusCode::FOUND);
    assert_eq!(resumed.headers()[header::LOCATION], targets[1]);
    let home = app
        .clone()
        .oneshot(oauth_request(
            "GET",
            "/en/mfa/challenge",
            &jar.header(),
            String::new(),
        )?)
        .await?;
    assert_eq!(home.status(), StatusCode::FOUND);
    assert_eq!(home.headers()[header::LOCATION], "/en/");
    let csrf: String =
        sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE account_id=$1")
            .bind(account)
            .fetch_one(&db.pool)
            .await?;
    for (index, target) in targets.iter().enumerate() {
        let consent = app
            .clone()
            .oneshot(oauth_request("GET", target, &jar.header(), String::new())?)
            .await?;
        assert_eq!(consent.status(), StatusCode::OK, "tab {index}");
        let fields = target.split_once('?').ok_or("query")?.1;
        let approved = app
            .clone()
            .oneshot(oauth_request(
                "POST",
                "/oauth/authorize",
                &jar.header(),
                format!("{fields}&decision=approve&_csrf={csrf}"),
            )?)
            .await?;
        assert_eq!(approved.status(), StatusCode::FOUND, "tab {index}");
        let callback = approved.headers()[header::LOCATION].to_str()?;
        assert!(callback.ends_with(&format!("&state={}", states[index])));
    }
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn oauth_selected_attempt_outranks_stale_staff_return_after_mfa() -> OAuthTestResult {
    let name = "oauth_selected_attempt_outranks_stale_staff_return_after_mfa";
    if std::env::var(OAUTH_CHILD).as_deref() != Ok(name) {
        return oauth_test_child(name);
    }
    let db = database::Database::open()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL is required")?;
    let account = oauth_account(&db).await?;
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let enrollment = mfa
        .enroll(account, OAUTH_PASSWORD)
        .await?
        .ok_or("enrollment")?;
    let secret = totp_rs::Secret::try_from_base32(&enrollment.secret)?;
    let totp = totp_rs::Builder::new().with_secret(secret).build()?;
    let codes = mfa
        .confirm(
            account,
            OAUTH_PASSWORD,
            &totp.generate_current().to_string(),
        )
        .await?
        .ok_or("confirmation")?;
    let app = configured(oauth_browser(&db), db.pool.clone(), None).await?;
    let target = format!(
        "/oauth/authorize?{}",
        oauth_query_for("state-from-selected-tab")?
    );
    let mut jar = OAuthJar::default();
    let first = app
        .clone()
        .oneshot(oauth_request("GET", &target, "", String::new())?)
        .await?;
    assert_eq!(first.status(), StatusCode::SEE_OTHER);
    jar.apply(&first);
    let login = first.headers()[header::LOCATION].to_str()?.to_owned();
    let (action, csrf) = oauth_form(
        app.clone()
            .oneshot(oauth_request("GET", &login, &jar.header(), String::new())?)
            .await?,
    )
    .await?;
    let staged = app
        .clone()
        .oneshot(oauth_request(
            "POST",
            &action,
            &jar.header(),
            format!("_csrf={csrf}&email={OAUTH_EMAIL}&password=test+password"),
        )?)
        .await?;
    assert_eq!(staged.status(), StatusCode::FOUND);
    jar.apply(&staged);
    let challenge = staged.headers()[header::LOCATION].to_str()?.to_owned();
    // Another tab on the shared staff host left a role confirmation return.
    sqlx::query(
        "UPDATE web_sessions SET data=data||jsonb_build_object('identity.staff_return',
             '/en/admin/roles/confirm'::text) WHERE data ? 'mfa_pending'",
    )
    .execute(&db.pool)
    .await?;
    let (action, csrf) = oauth_form(
        app.clone()
            .oneshot(oauth_request(
                "GET",
                &challenge,
                &jar.header(),
                String::new(),
            )?)
            .await?,
    )
    .await?;
    let complete = app
        .oneshot(oauth_request(
            "POST",
            &action,
            &jar.header(),
            format!("_csrf={csrf}&code={}", codes[0]),
        )?)
        .await?;
    assert_eq!(complete.status(), StatusCode::FOUND);
    assert_eq!(complete.headers()[header::LOCATION], target.as_str());
    db.close().await?;
    Ok(())
}

/// The shell's anonymous gate still applies to routes that the MFA wrapper
/// dispatches through its outer fallback service.
#[tokio::test]
async fn configured_mfa_keeps_anonymous_gates_for_wrapped_routes() -> OAuthTestResult {
    let name = "configured_mfa_keeps_anonymous_gates_for_wrapped_routes";
    if std::env::var(OAUTH_CHILD).as_deref() != Ok(name) {
        return oauth_test_child(name);
    }
    let db = database::Database::open()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL is required")?;
    let private = || async { "private page" };
    let inner = Router::new()
        .route("/{lang}/account", get(private))
        .route("/{lang}/account/journal/reports", get(private))
        .route("/{lang}/account/privacy/export", get(private))
        .route("/{lang}/atlas/places", get(private));
    let mut registry = oteryn_ui::Registry::default();
    registry.login = true;
    registry.section(
        true,
        "reports",
        "shell-reports",
        "account/journal/reports",
        oteryn_ui::Group::Account,
        false,
    );
    let app = configured(inner, db.pool.clone(), None).await?.layer(
        axum::middleware::from_fn_with_state(
            oteryn_web::chrome::Shell {
                registry,
                sessions: SessionLayer::new(db.pool.clone()),
            },
            oteryn_web::chrome::middleware,
        ),
    );
    let get_page = |path: &str, header: Option<(&'static str, &'static str)>| {
        let mut request = axum::http::Request::get(path).header(header::ACCEPT, "text/html");
        if let Some((name, value)) = header {
            request = request.header(name, value);
        }
        request.body(axum::body::Body::empty())
    };
    let account = app.clone().oneshot(get_page("/pl/account", None)?).await?;
    assert_eq!(account.status(), StatusCode::SEE_OTHER);
    assert_eq!(account.headers()[header::LOCATION], "/pl/login");
    let now = sqlx::types::time::OffsetDateTime::now_utc();
    let week = now.unix_timestamp().div_euclid(86400) * 86400
        - (i64::from(now.weekday().number_days_from_monday()) + 14) * 86400;
    let report = format!("/en/account/journal/reports?week={week}");
    let response = app.clone().oneshot(get_page(&report, None)?).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers()[header::LOCATION],
        format!(
            "/en/login?{}",
            serde_urlencoded::to_string([("report", report.as_str())])?
        )
        .as_str()
    );
    let export = app
        .clone()
        .oneshot(get_page(
            "/en/account/privacy/export",
            Some(("cookie", "__Host-oteryn_session=not-a-session-id")),
        )?)
        .await?;
    assert_eq!(export.status(), StatusCode::BAD_REQUEST);
    let places = app
        .clone()
        .oneshot(get_page(
            "/en/atlas/places",
            Some(("x-oteryn-atlas-layer", "hunting-places")),
        )?)
        .await?;
    assert_eq!(places.status(), StatusCode::NO_CONTENT);
    // An unmounted feature is still answered by the router.
    let unmounted = app.oneshot(get_page("/en/support/tickets", None)?).await?;
    assert_eq!(unmounted.status(), StatusCode::NOT_FOUND);
    db.close().await?;
    Ok(())
}

/// A configured public origin written with a trailing slash or default port
/// still matches the Origin header browsers send on MFA forms.
#[test]
fn postgres_configured_mfa_accepts_browser_serialized_origin()
-> Result<(), Box<dyn std::error::Error>> {
    const CHILD: &str = "PORTAL_MFA_ORIGIN_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return Ok(());
    }
    if std::env::var_os("PORTAL_TEST_DATABASE_URL").is_none() {
        eprintln!("SKIPPED MFA origin PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    }
    for configured in [
        "https://portal.example.test/",
        "https://PORTAL.example.test:443/",
    ] {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "mfa_http::tests::configured_mfa_origin_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD, "1")
            .env("OTERYN_ACCOUNT_LOGIN", "true")
            .env("OTERYN_ACCOUNT_MFA", "true")
            .env("OTERYN_MFA_KEY", "07".repeat(32))
            .env("OTERYN_PUBLIC_ORIGIN", configured)
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{configured}\n{stdout}\n{stderr}");
        assert!(stdout.contains("1 passed"), "{stdout}\n{stderr}");
    }
    Ok(())
}
#[tokio::test]
async fn configured_mfa_origin_child() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var_os("PORTAL_MFA_ORIGIN_CHILD").is_none() {
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let app = configured(
        crate::login_http::configured_router(db.pool.clone()),
        db.pool.clone(),
        None,
    )
    .await?;
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::get("/en/login")
                .header(header::HOST, "portal.example.test")
                .body(axum::body::Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()[header::SET_COOKIE]
        .to_str()?
        .split(';')
        .next()
        .ok_or("cookie")?
        .to_owned();
    let body = String::from_utf8(
        axum::body::to_bytes(response.into_body(), 65536)
            .await?
            .to_vec(),
    )?;
    let csrf = body
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .and_then(|v| v.split('"').next())
        .ok_or("csrf")?
        .to_owned();
    let challenge = |origin: &'static str| -> Result<_, Box<dyn std::error::Error>> {
        Ok(axum::http::Request::builder()
            .method("POST")
            .uri("/en/mfa/challenge")
            .header(header::HOST, "portal.example.test")
            .header(header::COOKIE, &cookie)
            .header(header::ORIGIN, origin)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .extension(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>()?))
            .body(axum::body::Body::from(format!("_csrf={csrf}&code=000000")))?)
    };
    let foreign = app
        .clone()
        .oneshot(challenge("https://other.example.test")?)
        .await?;
    assert_eq!(foreign.status(), StatusCode::FORBIDDEN);
    let same = app
        .oneshot(challenge("https://portal.example.test")?)
        .await?;
    assert_ne!(same.status(), StatusCode::FORBIDDEN);
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn totp_login_challenge_offers_no_email_code() -> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let id: uuid::Uuid = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES('mailbox@example.test',$1,'active','en',now()) RETURNING id")
        .bind(oteryn_identity::password::hash("test password")?)
        .fetch_one(&db.pool)
        .await?;
    let enrollment = mfa.enroll(id, "test password").await?.ok_or("enrollment")?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let code = totp_rs::Builder::new()
        .with_secret(totp_rs::Secret::try_from_base32(&enrollment.secret)?)
        .build()?
        .generate(now)
        .to_string();
    mfa.confirm(id, "test password", &code)
        .await?
        .ok_or("confirm")?;
    let mut layer = SessionLayer::new(db.pool.clone());
    layer.csrf.trusted_origins = vec!["https://portal.example.test".into()];
    let app = compose(Router::new(), db.pool.clone(), mfa, layer, false);
    let first_cookie = |response: &Response| -> Result<String, Box<dyn std::error::Error>> {
        Ok(response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .rfind(|v| v.starts_with(session::COOKIE_NAME) && !v.contains("Max-Age=0"))
            .ok_or("cookie")?
            .split(';')
            .next()
            .ok_or("cookie")?
            .to_owned())
    };
    let csrf_of = |body: &str| -> Result<String, Box<dyn std::error::Error>> {
        Ok(body
            .split("name=\"_csrf\" value=\"")
            .nth(1)
            .and_then(|v| v.split('"').next())
            .ok_or("csrf")?
            .to_owned())
    };
    let post = |path: &str, cookie: &str, body: String| {
        axum::http::Request::post(path)
            .header(header::COOKIE, cookie)
            .header(header::ORIGIN, "https://portal.example.test")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .extension(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>().ok()?))
            .body(axum::body::Body::from(body))
            .ok()
    };
    let login = app
        .clone()
        .oneshot(axum::http::Request::get("/en/login").body(axum::body::Body::empty())?)
        .await?;
    let cookie = first_cookie(&login)?;
    let body = String::from_utf8(
        axum::body::to_bytes(login.into_body(), 32768)
            .await?
            .to_vec(),
    )?;
    let csrf = csrf_of(&body)?;
    let submitted = app
        .clone()
        .oneshot(
            post(
                "/en/login",
                &cookie,
                format!("_csrf={csrf}&email=mailbox%40example.test&password=test+password"),
            )
            .ok_or("login request")?,
        )
        .await?;
    assert_eq!(submitted.headers()[header::LOCATION], "/en/mfa/challenge");
    let cookie = first_cookie(&submitted)?;
    let page = app
        .clone()
        .oneshot(
            axum::http::Request::get("/en/mfa/challenge")
                .header(header::COOKIE, &cookie)
                .body(axum::body::Body::empty())?,
        )
        .await?;
    let html = String::from_utf8(
        axum::body::to_bytes(page.into_body(), 65536)
            .await?
            .to_vec(),
    )?;
    assert!(!html.contains("/mfa/email"));
    let csrf = csrf_of(&html)?;
    let email = app
        .clone()
        .oneshot(post("/en/mfa/email", &cookie, format!("_csrf={csrf}")).ok_or("email request")?)
        .await?;
    // The e-mailed code fallback no longer exists.
    assert_eq!(email.status(), StatusCode::NOT_FOUND);
    let issued: i64 =
        sqlx::query_scalar("SELECT count(*) FROM account_mfa_tokens WHERE purpose='email'")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(issued, 0, "no e-mailed code is issued for a TOTP account");
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn postgres_enrolled_owner_replaces_recovery_codes_in_both_locales()
-> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let id: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES('replace@example.test',$1,'active','en',now()) RETURNING id",
    )
    .bind(oteryn_identity::password::hash("test password")?)
    .fetch_one(&db.pool)
    .await?;
    let enrollment = mfa.enroll(id, "test password").await?.ok_or("enroll")?;
    let totp = totp_rs::Builder::new()
        .with_secret(totp_rs::Secret::try_from_base32(&enrollment.secret)?)
        .build()?;
    let start = oteryn_db::test_support::unix_seconds_early_in_totp_step().await;
    let mut codes = mfa
        .confirm(id, "test password", &totp.generate(start - 30).to_string())
        .await?
        .ok_or("confirm")?;
    let hashes = || {
        sqlx::query_scalar::<_, Vec<u8>>(
            "SELECT code_hash FROM account_recovery_codes WHERE account_id=$1 ORDER BY code_hash",
        )
        .bind(id)
        .fetch_all(&db.pool)
    };
    let app = compose(
        Router::new(),
        db.pool.clone(),
        mfa.clone(),
        SessionLayer::new(db.pool.clone()),
        false,
    );
    let peer = ConnectInfo(SocketAddr::from(([192, 0, 2, 83], 1234)));
    let session_cookie = |response: &Response| {
        response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .rfind(|v| v.starts_with(session::COOKIE_NAME) && !v.contains("Max-Age=0"))
            .and_then(|v| v.split(';').next())
            .map(str::to_owned)
            .ok_or("cookie")
    };
    let html = async |response: Response| -> Result<String, Box<dyn std::error::Error>> {
        Ok(String::from_utf8(
            axum::body::to_bytes(response.into_body(), 65536)
                .await?
                .to_vec(),
        )?)
    };
    let csrf_of = |html: &str| {
        html.split("name=\"_csrf\" value=\"")
            .nth(1)
            .and_then(|v| v.split('"').next())
            .map(str::to_owned)
            .ok_or("csrf")
    };
    let get = |path: &str, cookie: &str| {
        axum::http::Request::get(path)
            .header(header::COOKIE, cookie)
            .body(axum::body::Body::empty())
    };
    let post = |path: &str, cookie: &str, body: String| {
        axum::http::Request::post(path)
            .header(header::COOKIE, cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .extension(peer)
            .body(axum::body::Body::from(body))
    };
    for (step, lang) in ["en", "pl"].into_iter().enumerate() {
        sqlx::query("UPDATE accounts SET mail_locale=$2 WHERE id=$1")
            .bind(id)
            .bind(lang)
            .execute(&db.pool)
            .await?;
        // The owner signs in with a saved recovery code and replaces the set.
        let page = app
            .clone()
            .oneshot(get(&format!("/{lang}/login"), "")?)
            .await?;
        let guest = session_cookie(&page)?;
        let csrf = csrf_of(&html(page).await?)?;
        let signed = app
            .clone()
            .oneshot(post(
                &format!("/{lang}/login"),
                &guest,
                format!("_csrf={csrf}&email=replace%40example.test&password=test+password"),
            )?)
            .await?;
        assert_eq!(
            signed.headers()[header::LOCATION],
            format!("/{lang}/mfa/challenge").as_str()
        );
        let pending = session_cookie(&signed)?;
        let challenge = app
            .clone()
            .oneshot(get(&format!("/{lang}/mfa/challenge"), &pending)?)
            .await?;
        let csrf = csrf_of(&html(challenge).await?)?;
        let verified = app
            .clone()
            .oneshot(post(
                &format!("/{lang}/mfa/challenge"),
                &pending,
                format!("_csrf={csrf}&code={}", codes[0]),
            )?)
            .await?;
        assert_eq!(verified.status(), StatusCode::FOUND);
        let cookie = session_cookie(&verified)?;
        let settings = app
            .clone()
            .oneshot(get(&format!("/{lang}/mfa"), &cookie)?)
            .await?;
        assert_eq!(settings.status(), StatusCode::OK);
        let page = html(settings).await?;
        assert!(page.contains(&format!("action=\"/{lang}/mfa/manage\"")));
        assert!(page.contains("value=\"rotate_codes\""));
        assert!(!page.contains("<textarea"));
        let csrf = csrf_of(&page)?;
        let previous = hashes().await?;
        assert_eq!(previous.len(), 7);
        let code = totp.generate(start + 30 * step as u64);
        let refused = app
            .clone()
            .oneshot(post(
                &format!("/{lang}/mfa/manage"),
                &cookie,
                format!("_csrf={csrf}&action=rotate_codes&password=wrong&code={code}"),
            )?)
            .await?;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        assert_eq!(hashes().await?, previous);
        let replaced = app
            .clone()
            .oneshot(post(
                &format!("/{lang}/mfa/manage"),
                &cookie,
                format!("_csrf={csrf}&action=rotate_codes&password=test+password&code={code}"),
            )?)
            .await?;
        assert_eq!(replaced.status(), StatusCode::OK);
        assert_eq!(replaced.headers()[header::CONTENT_LANGUAGE], lang);
        let page = html(replaced).await?;
        let shown: Vec<String> = page
            .split("rows=\"2\">")
            .skip(1)
            .filter_map(|rest| rest.split("</textarea>").next())
            .map(str::to_owned)
            .collect();
        assert_eq!(shown.len(), 8, "{page}");
        let current = hashes().await?;
        assert_eq!(current.len(), 8);
        assert!(current.iter().all(|hash| !previous.contains(hash)));
        assert!(codes.iter().all(|old| !shown.contains(old)));
        // The replacement signs the browser out; the new codes are the way back in.
        let signed_out = app
            .clone()
            .oneshot(get(&format!("/{lang}/mfa"), &cookie)?)
            .await?;
        assert_eq!(
            signed_out.headers()[header::LOCATION],
            format!("/{lang}/login").as_str()
        );
        codes = shown;
    }
    let audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE actor=$1 AND action='mfa.recovery_codes_rotated'",
    )
    .bind(id)
    .fetch_one(&db.pool)
    .await?;
    let notices: Vec<String> = sqlx::query_scalar(
        "SELECT e.subject FROM email_outbox e JOIN outbox o ON o.kind='notify.email' AND o.payload=to_jsonb(e.id::text)
         WHERE e.account_id=$1 AND e.category='security' AND e.subject IN ('New backup codes','Nowe kody zapasowe') ORDER BY e.subject",
    ).bind(id).fetch_all(&db.pool).await?;
    assert_eq!(notices, ["New backup codes", "Nowe kody zapasowe"]);
    assert_eq!(audits, 2);
    db.close().await
}

#[tokio::test]
async fn postgres_report_continuation_survives_mfa_retry_and_session_rotation()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::login_http::tests::{
        assert_report, attribute, body, cookie, csrf, earlier_report_week, location, request,
        with_report_routes,
    };
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let mfa = Mfa::new(pool.clone(), [7; 32]);
    let (owner, codes) = enroll_browser_account(&db, &mfa).await?;
    let app = || {
        let app = compose(
            Router::new(),
            pool.clone(),
            mfa.clone(),
            SessionLayer::new(pool.clone()),
            false,
        );
        with_report_routes(app, pool, owner, true)
    };
    let app = app();
    let week = earlier_report_week();
    let target = format!("/pl/account/journal/reports?week={week}");
    let sign_in = location(
        &app.clone()
            .oneshot(request("GET", &target, "", "")?)
            .await?,
    )?;
    let response = app
        .clone()
        .oneshot(request("GET", &sign_in, "", "")?)
        .await?;
    let guest = cookie(&response)?;
    let html = body(response).await?;
    let password_post = attribute(&html, "action=\"")?;
    assert_eq!(password_post, sign_in);
    assert!(password_post.starts_with("/pl/login?report="));
    let form = format!(
        "_csrf={}&email=browser%40example.test&password=test+password",
        csrf(&html)?
    );
    let response = app
        .clone()
        .oneshot(request("POST", password_post, &guest, &form)?)
        .await?;
    let challenge = location(&response)?;
    let pending = cookie(&response)?;
    assert_ne!(pending, guest);
    assert_eq!(challenge, sign_in.replace("/pl/login", "/pl/mfa/challenge"));
    assert_eq!(
        app.clone()
            .oneshot(request("GET", &target, &pending, "")?)
            .await?
            .status(),
        StatusCode::SEE_OTHER
    );

    let response = app
        .clone()
        .oneshot(request("GET", &challenge, &pending, "")?)
        .await?;
    let html = body(response).await?;
    let challenge_post = attribute(&html, "action=\"")?;
    assert_eq!(challenge_post, challenge);
    let token = csrf(&html)?;
    let refused = app
        .clone()
        .oneshot(request("POST", challenge_post, &pending, "code=invalid")?)
        .await?;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let refused = app
        .clone()
        .oneshot(request(
            "POST",
            challenge_post,
            &pending,
            &format!("_csrf={token}&code=invalid"),
        )?)
        .await?;
    assert_eq!(location(&refused)?, challenge);

    // An expired pending credential returns to the same login URL and requires
    // a new password attempt. It cannot be restored by replaying the form.
    sqlx::query("UPDATE account_mfa_tokens SET expires_at=now()-interval '1 second' WHERE account_id=$1 AND purpose='challenge'")
        .bind(owner).execute(pool).await?;
    let answer = format!("_csrf={token}&code={}&remember=yes", codes[0]);
    let expired = app
        .clone()
        .oneshot(request("POST", challenge_post, &pending, &answer)?)
        .await?;
    assert_eq!(location(&expired)?, sign_in);
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            password_post,
            &pending,
            &format!("_csrf={token}&email=browser%40example.test&password=test+password"),
        )?)
        .await?;
    assert_eq!(location(&response)?, challenge);
    let current = cookie(&response)?;
    let response = app
        .clone()
        .oneshot(request("GET", &challenge, &current, "")?)
        .await?;
    let html = body(response).await?;
    let answer = format!("_csrf={}&code={}&remember=yes", csrf(&html)?, codes[0]);
    let signed_in = app
        .clone()
        .oneshot(request("POST", &challenge, &current, &answer)?)
        .await?;
    assert_eq!(location(&signed_in)?, target);
    let trusted = browser_cookie(&signed_in, TRUSTED)?;
    let authenticated = browser_cookie(&signed_in, session::COOKIE_NAME)?;
    assert_report(&app, &target, authenticated, week).await?;
    assert_eq!(
        app.clone()
            .oneshot(request("POST", &challenge, &current, &answer)?)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );

    // A separate browser session can use the existing trusted-device branch.
    let response = app
        .clone()
        .oneshot(request("GET", &sign_in, "", "")?)
        .await?;
    let guest = cookie(&response)?;
    let html = body(response).await?;
    let form = format!(
        "_csrf={}&email=browser%40example.test&password=test+password",
        csrf(&html)?
    );
    let signed_in = app
        .clone()
        .oneshot(request(
            "POST",
            &sign_in,
            &format!("{guest}; {trusted}"),
            &form,
        )?)
        .await?;
    assert_eq!(location(&signed_in)?, target);
    let authenticated = browser_cookie(&signed_in, session::COOKIE_NAME)?;
    assert_report(&app, &target, authenticated, week).await?;
    db.close().await
}

fn browser_cookie<'a>(
    response: &'a Response,
    name: &str,
) -> Result<&'a str, Box<dyn std::error::Error>> {
    response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| {
            value
                .to_str()
                .ok()?
                .split_once(';')
                .map(|(cookie, _)| cookie)
        })
        .find(|value| value.split_once('=').is_some_and(|(key, _)| key == name))
        .ok_or_else(|| format!("missing {name} cookie").into())
}

/// Sign-in with MFA is configured from the environment, so `test` runs its body
/// in a child process that carries it. Returns whether this is the child.
fn configured_login_child(test: &str) -> Result<bool, Box<dyn std::error::Error>> {
    const CHILD: &str = "OTERYN_TEST_CLOSED_CONNECTION_LOGIN_CHILD";
    if std::env::var_os("PORTAL_TEST_DATABASE_URL").is_none() {
        return Ok(false);
    }
    if std::env::var_os(CHILD).is_some() {
        return Ok(true);
    }
    let output = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", test])
        .env(CHILD, "1")
        .env("OTERYN_ACCOUNT_LOGIN", "true")
        .env("OTERYN_ACCOUNT_MFA", "true")
        .env("OTERYN_MFA_KEY", "07".repeat(32))
        .output()?;
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(false)
}

#[tokio::test]
async fn postgres_closed_connection_is_not_a_login_attempt()
-> Result<(), Box<dyn std::error::Error>> {
    if !configured_login_child(
        "mfa_http::tests::postgres_closed_connection_is_not_a_login_attempt",
    )? {
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let app = configured(
        crate::login_http::configured_router(db.pool.clone()),
        db.pool.clone(),
        None,
    )
    .await?;
    crate::login_http::tests::closed_connection_is_no_attempt(&db.pool, app).await?;
    db.close().await
}

#[tokio::test]
async fn postgres_closed_connection_keeps_the_rotated_session()
-> Result<(), Box<dyn std::error::Error>> {
    if !configured_login_child(
        "mfa_http::tests::postgres_closed_connection_keeps_the_rotated_session",
    )? {
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = oteryn_db::test_support::untested_pool(&db.pool).await?;
    let app = configured(
        crate::login_http::configured_router(pool.clone()),
        pool.clone(),
        None,
    )
    .await?;
    crate::login_http::tests::rotated_session_reaches_the_browser(&pool, app).await?;
    pool.close().await;
    db.close().await
}

#[tokio::test]
async fn postgres_refused_sign_in_record_leaves_no_session()
-> Result<(), Box<dyn std::error::Error>> {
    if !configured_login_child(
        "mfa_http::tests::postgres_refused_sign_in_record_leaves_no_session",
    )? {
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let app = configured(
        crate::login_http::configured_router(db.pool.clone()),
        db.pool.clone(),
        None,
    )
    .await?;
    crate::login_http::tests::refused_record_leaves_no_session(&db.pool, app).await?;
    db.close().await
}

#[tokio::test]
async fn postgres_changed_credentials_leave_no_session() -> Result<(), Box<dyn std::error::Error>> {
    if !configured_login_child("mfa_http::tests::postgres_changed_credentials_leave_no_session")? {
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let app = configured(
        crate::login_http::configured_router(db.pool.clone()),
        db.pool.clone(),
        None,
    )
    .await?;
    crate::login_http::tests::changed_credentials_leave_no_session(
        &db.pool,
        app,
        StatusCode::UNAUTHORIZED,
    )
    .await?;
    db.close().await
}

async fn charged(pool: &PgPool, policy: NamedPolicy) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT coalesce(sum(count),0)::bigint FROM web_rate_limits WHERE limiter_name=$1",
    )
    .bind(policy.name())
    .fetch_one(pool)
    .await
}

/// The waiting connections close when an attempt is counted. Its code is still
/// checked, and it is counted once.
#[tokio::test]
async fn postgres_closed_connection_does_not_lose_a_counted_challenge()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::login_http::tests::{body, cookie, csrf, location, request};
    use oteryn_db::test_support::{
        ConnectionLoss, connections_lost, lose_connections, untested_pool,
    };
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let pool = untested_pool(&db.pool).await?;
    let mfa = Mfa::new(pool.clone(), [7; 32]);
    let (id, codes) = enroll_browser_account(&db, &mfa).await?;
    let app = compose(
        Router::new(),
        pool.clone(),
        mfa,
        SessionLayer::new(pool.clone()),
        false,
    );
    let response = app
        .clone()
        .oneshot(request("GET", "/en/login", "", "")?)
        .await?;
    let guest = cookie(&response)?;
    let form = format!(
        "_csrf={}&email=browser%40example.test&password=test+password",
        csrf(&body(response).await?)?
    );
    let response = app
        .clone()
        .oneshot(request("POST", "/en/login", &guest, &form)?)
        .await?;
    let path = "/en/mfa/challenge";
    assert_eq!(location(&response)?, path);
    let pending = browser_cookie(&response, session::COOKIE_NAME)?.to_owned();
    let response = app
        .clone()
        .oneshot(request("GET", path, &pending, "")?)
        .await?;
    let token = csrf(&body(response).await?)?.to_owned();
    let policy = NamedPolicy::IdentityMfaChallengeIdentity;
    for (attempts, code, accepted) in [(1, "wrong", false), (2, codes[0].as_str(), true)] {
        lose_connections(
            &pool,
            ConnectionLoss::Waiting,
            1,
            "AFTER INSERT OR UPDATE ON web_rate_limits FOR EACH ROW
             WHEN (NEW.limiter_name='identity-mfa-challenge-identity')",
        )
        .await?;
        let response = app
            .clone()
            .oneshot(request(
                "POST",
                path,
                &pending,
                &format!("_csrf={token}&code={code}"),
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert!(connections_lost(&pool, 1).await?);
        assert_eq!(charged(&pool, policy).await?, attempts);
        let state: (i64, bool) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM audit_log WHERE actor=$1 AND action='mfa.refused'),
                    EXISTS(SELECT 1 FROM web_sessions WHERE account_id=$1)",
        )
        .bind(id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(state, (1, accepted));
    }
    pool.close().await;
    db.close().await
}

#[tokio::test]
async fn postgres_closed_connection_does_not_lose_a_counted_mfa_recovery()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::login_http::tests::{body, cookie, csrf, request};
    use oteryn_db::test_support::{
        ConnectionLoss, connections_lost, lose_connections, untested_pool,
    };
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let pool = untested_pool(&db.pool).await?;
    let mfa = Mfa::new(pool.clone(), [7; 32]);
    let (id, _) = enroll_browser_account(&db, &mfa).await?;
    let mut keys = oteryn_identity::recovery_key::RecoveryKeys::new(pool.clone());
    keys.enabled = oteryn_identity::recovery_key::Enabled(true);
    let key = keys.generate(id, "test password").await?;
    keys.confirm(id, "test password", &key).await?;
    let app = compose(
        Router::new(),
        pool.clone(),
        mfa.clone(),
        SessionLayer::new(pool.clone()),
        false,
    )
    .layer(Extension(FeatureFlags::from([RECOVERY_FEATURE.into()])));
    let path = "/en/mfa/disable";
    let response = app.clone().oneshot(request("GET", path, "", "")?).await?;
    let guest = cookie(&response)?;
    let token = csrf(&body(response).await?)?.to_owned();
    for (attempts, proof, enrolled) in [(1, "wrong", true), (2, key.as_str(), false)] {
        lose_connections(
            &pool,
            ConnectionLoss::Waiting,
            1,
            "AFTER INSERT OR UPDATE ON web_rate_limits FOR EACH ROW
             WHEN (NEW.limiter_name='identity-recovery-key-use')",
        )
        .await?;
        let form = serde_urlencoded::to_string([
            ("_csrf", token.as_str()),
            ("email", "browser@example.test"),
            ("recovery_key", proof),
        ])?;
        let response = app
            .clone()
            .oneshot(request("POST", path, &guest, &form)?)
            .await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert!(connections_lost(&pool, 1).await?);
        assert_eq!(
            charged(&pool, NamedPolicy::IdentityRecoveryKeyUse).await?,
            attempts
        );
        assert_eq!(mfa.enrolled(id).await?, enrolled);
    }
    pool.close().await;
    db.close().await
}

/// The waiting connections close when a trusted device's sign-in stores its
/// challenge. The device still signs in without a code.
#[tokio::test]
async fn postgres_closed_connection_does_not_lose_a_trusted_device()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::login_http::tests::{body, cookie, csrf, request};
    use oteryn_db::test_support::{
        ConnectionLoss, connections_lost, lose_connections, untested_pool,
    };
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let pool = untested_pool(&db.pool).await?;
    let mfa = Mfa::new(pool.clone(), [7; 32]);
    let (id, codes) = enroll_browser_account(&db, &mfa).await?;
    let challenge = mfa
        .begin_login(&Credentials {
            email: "browser@example.test".into(),
            password: "test password".into(),
        })
        .await?
        .ok_or("device challenge")?;
    let trusted = mfa
        .complete(&challenge.token, &codes[0], true)
        .await?
        .ok_or("device grant")?
        .trusted
        .ok_or("trusted device")?;
    let app = compose(
        Router::new(),
        pool.clone(),
        mfa,
        SessionLayer::new(pool.clone()),
        false,
    );
    let response = app
        .clone()
        .oneshot(request("GET", "/en/login", "", "")?)
        .await?;
    let guest = cookie(&response)?;
    let form = format!(
        "_csrf={}&email=browser%40example.test&password=test+password",
        csrf(&body(response).await?)?
    );
    lose_connections(
        &pool,
        ConnectionLoss::Waiting,
        1,
        "AFTER UPDATE ON web_sessions FOR EACH ROW
         WHEN (NEW.id_hash<>OLD.id_hash AND NEW.account_id IS NULL)",
    )
    .await?;
    let response = app
        .oneshot(request(
            "POST",
            "/en/login",
            &format!("{guest}; {TRUSTED}={trusted}"),
            &form,
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert!(connections_lost(&pool, 1).await?);
    browser_cookie(&response, TRUSTED)?;
    let signed_in: i64 =
        sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(signed_in, 1);
    pool.close().await;
    db.close().await
}

#[tokio::test]
async fn postgres_mfa_delivers_confirmed_rotations() -> Result<(), Box<dyn std::error::Error>> {
    let mut db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let (lost, relay) = crate::login_http::tests::exercise_rotation_commits(&mut db.pool).await?;
    browser_flow(&db, BrowserFlow::Standard).await?;
    assert!(lost.load(std::sync::atomic::Ordering::SeqCst) >= 2);
    relay.abort();
    db.close().await
}

#[test]
fn sign_in_recovery_navigation() -> Result<(), askama::Error> {
    for language in [Language::En, Language::Pl] {
        for enabled in [false, true] {
            for failed in [false, true] {
                let mut page = Page::new(language, "login", false);
                page.failed = failed;
                page.registration_available = enabled;
                page.recovery_links = RecoveryLinks {
                    password: enabled,
                    email: enabled,
                    key: enabled,
                    correction: enabled,
                };
                crate::login_http::tests::assert_recovery_links(
                    &page.render()?,
                    language.code(),
                    enabled,
                    failed,
                );
                page.step_up = true;
                crate::login_http::tests::assert_recovery_links(
                    &page.render()?,
                    language.code(),
                    false,
                    failed,
                );
            }
        }
    }
    Ok(())
}
