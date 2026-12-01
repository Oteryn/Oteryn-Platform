use super::{test_db as database, *};
use tower::ServiceExt;

#[test]
fn challenge_links_localized_retry_guidance_to_the_code_field() -> Result<(), askama::Error> {
    for (language, message) in [
        (Language::En, "The code could not be verified."),
        (Language::Pl, "Nie udało się potwierdzić kodu."),
    ] {
        let mut page = Page {
            lang: language.code(),
            language,
            staff: false,
            csrf: String::new(),
            mode: "challenge",
            failed: true,
            recovery_notice: String::new(),
            passkeys_enabled: false,
            recovery_enabled: false,
            secret: String::new(),
            codes: vec![],
            devices: vec![],
            turnstile: Widget::default(),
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
    tokio::time::timeout(std::time::Duration::from_secs(30), browser_flow(&db, false)).await??;
    db.close().await?;
    Ok(())
}
#[tokio::test]
async fn grant_write_failure_withholds_login() -> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    browser_flow(&db, true).await?;
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn mfa_challenge_outlives_guest_session() -> Result<(), Box<dyn std::error::Error>> {
    use axum::{body::Body, http::Request};
    use oteryn_web::session::SessionConfig;

    let Some(flag) = std::env::var_os("R4_MFA_EXPIRY_TEST") else {
        for flag in ["true", "false"] {
            let result = std::process::Command::new(std::env::current_exe()?)
                .args(["mfa_challenge_outlives_guest_session", "--nocapture"])
                .env("R4_MFA_EXPIRY_TEST", flag)
                .env("OTERYN_ACCOUNT_LOGIN", "true")
                .env("OTERYN_ACCOUNT_MFA", flag)
                .env("OTERYN_ACCOUNT_SESSIONS", "true")
                .env("OTERYN_MFA_KEY", "07".repeat(32))
                .status()?;
            assert!(result.success(), "MFA flag {flag}");
        }
        return Ok(());
    };

    if flag == "false" {
        let db = database::Database::open()
            .await?
            .ok_or("PostgreSQL required")?;
        let app = configured(
            crate::login_http::configured_router(db.pool.clone()),
            db.pool.clone(),
        )?;
        let mut navigation = oteryn_ui::Registry::default();
        oteryn_identity::navigation::register(&mut navigation);
        for lang in ["en", "pl"] {
            let chrome = navigation.chrome(lang, "/login", oteryn_ui::Account::Anonymous);
            assert!(chrome.link("account-mfa").is_none());
            assert!(chrome.link("account-remembered-devices").is_none());
            for (path, status) in [
                ("/login", StatusCode::OK),
                ("/mfa", StatusCode::NOT_FOUND),
                (CHALLENGE_PATH, StatusCode::NOT_FOUND),
            ] {
                let response = app
                    .clone()
                    .oneshot(Request::get(format!("/{lang}{path}")).body(Body::empty())?)
                    .await?;
                assert_eq!(response.status(), status);
            }
        }
        return db.close().await;
    }

    for (lang, idle, elapsed, status, destination) in [
        ("en", 120, 30, StatusCode::FOUND, Some("/en/")),
        ("pl", 120, 30, StatusCode::FOUND, Some("/pl/")),
        ("pl", 25, 30, StatusCode::FORBIDDEN, None),
        ("en", 600, 301, StatusCode::FOUND, Some("/en/login")),
    ] {
        let db = database::Database::open()
            .await?
            .ok_or("PostgreSQL required")?;
        let mfa = Mfa::new(db.pool.clone(), [7; 32]);
        let (account, codes) = enroll_browser_account(&db, &mfa).await?;
        let build_app = |pool: PgPool| {
            let app = crate::login_http::configured_router(pool.clone());
            let app = crate::sessions_http::configured(app, pool.clone());
            configured(app, pool).map(|app| {
                app.layer(Extension(SessionConfig {
                    idle_seconds: idle,
                    absolute_seconds: 3600,
                }))
            })
        };
        let app = build_app(db.pool.clone())?;
        let login_path = format!("/{lang}/login");
        let challenge_path = format!("/{lang}{CHALLENGE_PATH}");
        let peer = ConnectInfo("192.0.2.90:1234".parse::<SocketAddr>()?);
        let post = |path: &str, cookie: &str, form: String| {
            Request::post(path)
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .extension(peer)
                .body(Body::from(form))
        };
        let token = "a".repeat(64);
        let csrf = "b".repeat(64);
        let guest = format!("{}={token}", session::COOKIE_NAME);
        let session_id: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO web_sessions (id_hash,csrf_token,user_agent_summary,created_at,idle_expires_at,absolute_expires_at)
             VALUES ($1,$2,'guest',now()-interval '1 hour',now()+interval '20 seconds',now()+interval '20 seconds')
             RETURNING session_id",
        )
        .bind(oteryn_identity::verify::token_hash(&token))
        .bind(&csrf)
        .fetch_one(&db.pool)
        .await?;
        let response = app
            .oneshot(post(
                &login_path,
                &guest,
                format!("_csrf={csrf}&email=browser%40example.test&password=test+password"),
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(response.headers()[header::LOCATION], challenge_path);
        let pending = response.headers()[header::SET_COOKIE]
            .to_str()?
            .split(';')
            .next()
            .ok_or("challenge cookie")?;
        assert_ne!(guest, pending);

        // Move both deadlines back to model elapsed wall time without sleeping.
        let pending_csrf: String = sqlx::query_scalar(
            "UPDATE web_sessions SET idle_expires_at=idle_expires_at-make_interval(secs=>$2),
             absolute_expires_at=absolute_expires_at-make_interval(secs=>$2) WHERE session_id=$1
             RETURNING csrf_token",
        )
        .bind(session_id)
        .bind(f64::from(elapsed))
        .fetch_one(&db.pool)
        .await?;
        sqlx::query(
            "UPDATE account_mfa_tokens SET expires_at=expires_at-make_interval(secs=>$2)
             WHERE account_id=$1 AND purpose='challenge'",
        )
        .bind(account)
        .bind(f64::from(elapsed))
        .execute(&db.pool)
        .await?;
        let second_pool = db
            .pool
            .options()
            .clone()
            .connect_with((*db.pool.connect_options()).clone())
            .await?;
        let app = build_app(second_pool.clone())?;
        let answer = |cookie: &str, csrf: &str, code: &str| {
            post(&challenge_path, cookie, format!("_csrf={csrf}&code={code}"))
        };
        let response = app
            .clone()
            .oneshot(answer(&guest, &csrf, &codes[0])?)
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let mut bad_code = None;
        if elapsed == 30 && idle > elapsed {
            let response = app
                .clone()
                .oneshot(answer(pending, &csrf, &codes[0])?)
                .await?;
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            bad_code = Some(
                app.clone()
                    .oneshot(answer(pending, &pending_csrf, "invalid")?)
                    .await?,
            );
        }
        let owner = || {
            sqlx::query_scalar::<_, Option<uuid::Uuid>>(
                "SELECT account_id FROM web_sessions WHERE session_id=$1",
            )
            .bind(session_id)
            .fetch_one(&db.pool)
        };
        assert_eq!(owner().await?, None);
        let response = app
            .clone()
            .oneshot(answer(pending, &pending_csrf, &codes[0])?)
            .await?;
        assert_eq!(
            response.status(),
            status,
            "{lang}, idle {idle}, elapsed {elapsed}"
        );
        assert_eq!(
            response
                .headers()
                .get(header::LOCATION)
                .map(|value| value.to_str())
                .transpose()?,
            destination
        );
        if let Some(refused) = bad_code {
            assert_eq!(refused.status(), StatusCode::FOUND);
            assert_eq!(refused.headers()[header::LOCATION], challenge_path);
            assert_eq!(owner().await?, Some(account));
            let signed_in = response.headers()[header::SET_COOKIE]
                .to_str()?
                .split(';')
                .next()
                .ok_or("authenticated cookie")?;
            let sessions = app
                .clone()
                .oneshot(
                    Request::get(format!("/{lang}/account/sessions"))
                        .header(header::COOKIE, signed_in)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(sessions.status(), StatusCode::OK);
            let body = axum::body::to_bytes(sessions.into_body(), 32768).await?;
            assert!(std::str::from_utf8(&body)?.contains(&session_id.to_string()));
            let staff_sessions =
                oteryn_identity::sessions::staff_sessions(&second_pool, account).await?;
            assert_eq!(staff_sessions.len(), 1);
            assert_eq!(staff_sessions[0].0, "web");
            let replay = app
                .oneshot(answer(pending, &pending_csrf, &codes[0])?)
                .await?;
            assert_eq!(replay.status(), StatusCode::FORBIDDEN);
        } else {
            assert_eq!(owner().await?, None);
        }
        second_pool.close().await;
        db.close().await?;
    }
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
        "INSERT INTO accounts(email,password_hash,locale) VALUES('verify-mfa@example.test','unused','en') RETURNING id",
    ).fetch_one(&db.pool).await?;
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
    .body(axum::body::Body::empty())?;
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

async fn enroll_browser_account(
    db: &database::Database,
    mfa: &Mfa,
) -> Result<(uuid::Uuid, Vec<String>), Box<dyn std::error::Error>> {
    let (id, codes, _) = enroll_browser_factors(db, mfa).await?;
    Ok((id, codes))
}

async fn enroll_browser_factors(
    db: &database::Database,
    mfa: &Mfa,
) -> LoginTest<(uuid::Uuid, Vec<String>, totp_rs::TOTP)> {
    let id: uuid::Uuid = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES('browser@example.test',$1,'active','en',now()) RETURNING id").bind(oteryn_identity::password::hash("test password")?).fetch_one(&db.pool).await?;
    let enrollment = mfa.enroll(id, "test password").await?.ok_or("enrollment")?;
    let secret = totp_rs::Secret::Encoded(enrollment.secret).to_bytes()?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let totp = totp_rs::TOTP::new(totp_rs::Algorithm::SHA1, 6, 1, 30, secret)?;
    let code = totp.generate(now);
    let codes = mfa
        .confirm(id, "test password", &code)
        .await?
        .ok_or("confirm")?;
    Ok((id, codes, totp))
}

async fn browser_flow(
    db: &database::Database,
    reject_grant: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let (id, codes) = enroll_browser_account(db, &mfa).await?;
    let mut layer = SessionLayer::new(db.pool.clone());
    layer.csrf.trusted_origins = vec!["https://portal.example.test".into()];
    let app = compose(Router::new(), db.pool.clone(), mfa.clone(), layer);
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
    let bytes = axum::body::to_bytes(response.into_body(), 32768).await?;
    let body = String::from_utf8(bytes.to_vec())?;
    let csrf = body
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .and_then(|v| v.split('"').next())
        .ok_or("csrf")?;
    let request = |token: &str| -> Result<_, Box<dyn std::error::Error>> {
        Ok(axum::http::Request::builder()
            .method("POST")
            .uri("/en/login")
            .header(header::COOKIE, &cookie)
            .header(header::ORIGIN, "https://portal.example.test")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .extension(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>()?))
            .body(axum::body::Body::from(format!(
                "_csrf={token}&email=browser%40example.test&password=test+password"
            )))?)
    };
    // A stored authorize target survives the challenge rotation and is the
    // post-MFA destination, consumed once.
    let target = "/oauth/authorize?response_type=code&client_id=c&state=s";
    sqlx::query("UPDATE web_sessions SET data=data||jsonb_build_object('oauth_return',$1::text,'referral.code','invite-code') WHERE account_id IS NULL")
        .bind(target)
        .execute(&db.pool)
        .await?;
    let stored = || {
        sqlx::query_scalar::<_, Option<String>>(
            "SELECT string_agg(data->>'oauth_return', ',') FROM web_sessions",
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
    let refused = app.clone().oneshot(request("bad")?).await?;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let response = app.clone().oneshot(request(csrf)?).await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        response.headers().get(header::LOCATION).ok_or("location")?,
        "/en/mfa/challenge"
    );
    let cookie = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .rfind(|v| !v.contains("Max-Age=0"))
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
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .extension(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>()?))
            .body(axum::body::Body::from(format!(
                "_csrf={csrf}&code={code}&remember=yes"
            )))?)
    };
    assert_eq!(stored().await?.as_deref(), Some(target));
    let refused = app.clone().oneshot(challenge_request("bad")?).await?;
    assert_eq!(refused.status(), StatusCode::FOUND);
    assert_eq!(stored().await?.as_deref(), Some(target));
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE actor=$1 AND action='mfa.refused'",
    )
    .bind(id)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(audited, 1);
    if reject_grant {
        sqlx::query("ALTER TABLE web_sessions ADD CHECK (COALESCE(data->>'mfa_grant','') = '')")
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
        assert!(remaining_code(&db.pool, id, &codes[0]).await?);
        assert_login_count(&db.pool, id, 0).await?;
        let trusted: i64 = sqlx::query_scalar("SELECT count(*) FROM account_mfa_tokens WHERE account_id=$1 AND purpose IN ('grant','trusted')")
            .bind(id).fetch_one(&db.pool).await?;
        assert_eq!(trusted, 0);
        return Ok(());
    }
    let accepted = app.clone().oneshot(challenge_request(&codes[0])?).await?;
    assert_eq!(accepted.status(), StatusCode::FOUND);
    assert_eq!(
        accepted.headers().get(header::LOCATION).ok_or("location")?,
        target
    );
    assert_eq!(stored().await?, None);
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
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM email_outbox WHERE account_id=$1 AND category='security'"
        )
        .bind(id)
        .fetch_one(&db.pool)
        .await?,
        1
    );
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
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::post("/en/mfa/devices")
                .header(header::COOKIE, authenticated_cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .extension(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>()?))
                .body(axum::body::Body::from(format!(
                    "_csrf={authenticated_csrf}&device={device}"
                )))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        response.headers()[header::LOCATION],
        "/en/mfa#remembered-devices"
    );
    assert!(mfa.devices(id).await?.is_empty());
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::get("/en/mfa")
                .header(header::COOKIE, authenticated_cookie)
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

#[tokio::test]
async fn postgres_mfa_limits_and_missing_transport() -> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let context = Context {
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
        "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at)
         VALUES (sha256($1::bytea),$2,$3,'test',now()+interval '1 hour',now()+interval '1 day')",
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
            .env("OTERYN_ADMIN_HOST", "admin.example.test")
            .env("OTERYN_PUBLIC_ORIGIN", "https://portal.example.test")
            .env("OTERYN_MFA_KEY", "07".repeat(32))
            .status()?;
        assert!(result.success());
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let app = oteryn_web::register::configured(configured(Router::new(), db.pool.clone())?);
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let id:uuid::Uuid=sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES('browser@example.test',$1,'active','en',now()) RETURNING id").bind(oteryn_identity::password::hash("test password")?).fetch_one(&db.pool).await?;
    let enrollment = mfa.enroll(id, "test password").await?.ok_or("enrollment")?;
    let secret = totp_rs::Secret::Encoded(enrollment.secret).to_bytes()?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let code = totp_rs::TOTP::new(totp_rs::Algorithm::SHA1, 6, 1, 30, secret)?.generate(now);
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
                .header(header::HOST, "admin.example.test")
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
            .header(header::HOST, "admin.example.test")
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
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at) VALUES (sha256($1::bytea),$2,$3,'test',now()+interval '1 hour',now()+interval '1 day')")
        .bind(cookie.as_bytes()).bind(account).bind(&csrf).execute(&db.pool).await?;
    let app = compose(
        Router::new(),
        db.pool.clone(),
        Mfa::new(db.pool.clone(), [7; 32]),
        SessionLayer::new(db.pool.clone()),
    );
    for (method, path) in [
        ("GET", "challenge"),
        ("POST", "challenge"),
        ("POST", "email"),
    ] {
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
    let secret = totp_rs::Secret::Encoded(enrollment.secret).to_bytes()?;
    let code =
        totp_rs::TOTP::new(totp_rs::Algorithm::SHA1, 6, 1, 30, secret)?.generate_current()?;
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
    let app = compose(Router::new(), pool.clone(), mfa.clone(), layer);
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
    let success = app.clone().oneshot(submit(&key, csrf)?).await?;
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
    let secret = totp_rs::Secret::Encoded(enrollment.secret).to_bytes()?;
    let code =
        totp_rs::TOTP::new(totp_rs::Algorithm::SHA1, 6, 1, 30, secret)?.generate_current()?;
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
    let secret = totp_rs::Secret::Encoded(enrollment.secret).to_bytes()?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let code = totp_rs::TOTP::new(totp_rs::Algorithm::SHA1, 6, 1, 30, secret)?.generate(now);
    mfa.confirm(id, "test password", &code)
        .await?
        .ok_or("confirm")?;
    let mut layer = SessionLayer::new(db.pool.clone());
    layer.csrf.trusted_origins = vec!["https://portal.example.test".into()];
    let app = compose(Router::new(), db.pool.clone(), mfa.clone(), layer);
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
    let secret = totp_rs::Secret::Encoded(enrollment.secret).to_bytes()?;
    let code =
        totp_rs::TOTP::new(totp_rs::Algorithm::SHA1, 6, 1, 30, secret)?.generate_current()?;
    let cookie = "a".repeat(64);
    let csrf = "b".repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at) VALUES(sha256($1::bytea),$2,$3,'test',now()+interval '1 hour',now()+interval '2 hours')")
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
    assert!(
        response.headers()[header::SET_COOKIE]
            .to_str()?
            .contains("Max-Age=0")
    );
    let html = String::from_utf8(
        axum::body::to_bytes(response.into_body(), 100_000)
            .await?
            .to_vec(),
    )?;
    assert_eq!(html.matches("<textarea").count(), 8);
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

type LoginTest<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn mfa_browser_app(pool: &PgPool) -> Router {
    compose(
        Router::new(),
        pool.clone(),
        Mfa::new(pool.clone(), [7; 32]),
        SessionLayer::new(pool.clone()),
    )
}

struct Guest {
    cookie: String,
    csrf: String,
}

impl Guest {
    fn post(&self, path: &str, fields: &str) -> LoginTest<axum::http::Request<axum::body::Body>> {
        Ok(axum::http::Request::post(path)
            .header(header::COOKIE, &self.cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .extension(ConnectInfo("192.0.2.14:1234".parse::<SocketAddr>()?))
            .body(axum::body::Body::from(format!(
                "_csrf={}&{fields}",
                self.csrf
            )))?)
    }

    async fn login_page(app: &Router, lang: &str) -> LoginTest<Self> {
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::get(format!("/{lang}/login"))
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = response_cookie(&response, session::COOKIE_NAME)?;
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024).await?;
        let csrf = std::str::from_utf8(&body)?
            .split_once("name=\"_csrf\" value=\"")
            .and_then(|(_, rest)| rest.split_once('"'))
            .ok_or("CSRF field")?
            .0
            .to_owned();
        Ok(Self { cookie, csrf })
    }

    async fn challenge(app: &Router, pool: &PgPool, lang: &str) -> LoginTest<Self> {
        let guest = Self::login_page(app, lang).await?;
        let response = app.clone().oneshot(guest.password(lang)?).await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(
            response.headers()[header::LOCATION],
            format!("/{lang}{CHALLENGE_PATH}")
        );
        let cookie = response_cookie(&response, session::COOKIE_NAME)?;
        let csrf: String =
            sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=$1")
                .bind(cookie_hash(&cookie)?)
                .fetch_one(pool)
                .await?;
        Ok(Self { cookie, csrf })
    }

    fn password(&self, lang: &str) -> LoginTest<axum::http::Request<axum::body::Body>> {
        self.post(
            &format!("/{lang}/login"),
            "email=browser%40example.test&password=test+password",
        )
    }

    fn answer(&self, lang: &str, code: &str) -> LoginTest<axum::http::Request<axum::body::Body>> {
        self.post(
            &format!("/{lang}{CHALLENGE_PATH}"),
            &format!("code={code}&remember=yes"),
        )
    }
}

fn cookie_hash(cookie: &str) -> LoginTest<Vec<u8>> {
    Ok(oteryn_identity::mfa::digest(
        cookie.split_once('=').ok_or("cookie")?.1,
    ))
}

fn response_cookie(response: &Response, name: &str) -> LoginTest<String> {
    Ok(response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|v| v.split_once(';'))
        .map(|(cookie, _)| cookie)
        .find(|cookie| cookie.split_once('=').is_some_and(|(key, _)| key == name))
        .ok_or("response cookie")?
        .to_owned())
}

async fn second_worker(pool: &PgPool) -> Result<PgPool, sqlx::Error> {
    pool.options()
        .clone()
        .connect_with((*pool.connect_options()).clone())
        .await
}

async fn remaining_code(
    pool: &PgPool,
    account: uuid::Uuid,
    code: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM account_recovery_codes WHERE account_id=$1 AND code_hash=$2)",
    )
    .bind(account)
    .bind(oteryn_identity::mfa::digest(code))
    .fetch_one(pool)
    .await
}

#[tokio::test]
async fn postgres_mfa_factor_survives_browser_expiry_or_rotation_while_post_waits() -> LoginTest {
    for (lang, rotated) in [("en", false), ("pl", true)] {
        let db = database::Database::open()
            .await?
            .ok_or("PostgreSQL required")?;
        let mfa = Mfa::new(db.pool.clone(), [7; 32]);
        let (account, codes) = enroll_browser_account(&db, &mfa).await?;
        let app = mfa_browser_app(&db.pool);
        let pending = Guest::challenge(&app, &db.pool, lang).await?;
        let worker = second_worker(&db.pool).await?;
        let mut lock = worker.begin().await?;
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *lock)
            .await?;
        sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
            .bind(account)
            .execute(&mut *lock)
            .await?;

        let answer = tokio::spawn(app.clone().oneshot(pending.answer(lang, &codes[0])?));
        let observer = second_worker(&db.pool).await?;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
                ).bind(pid).fetch_one(&observer).await?;
                if waiting {
                    return Ok::<_, sqlx::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await??;
        // The request has passed CSRF and read the pending key. Change the browser
        // as a separate request would, while the account check is still waiting.
        if rotated {
            sqlx::query(
                "UPDATE web_sessions SET id_hash=$2,csrf_token=$3,data='{}' WHERE id_hash=$1",
            )
            .bind(cookie_hash(&pending.cookie)?)
            .bind(oteryn_identity::mfa::digest(&"a".repeat(64)))
            .bind("b".repeat(64))
            .execute(&observer)
            .await?;
        } else {
            sqlx::query("UPDATE web_sessions SET absolute_expires_at=clock_timestamp()-interval '1 second' WHERE id_hash=$1")
                .bind(cookie_hash(&pending.cookie)?).execute(&observer).await?;
        }
        lock.rollback().await?;
        let response = tokio::time::timeout(Duration::from_secs(5), answer).await???;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(
            response.headers()[header::LOCATION],
            format!("/{lang}/login")
        );
        assert!(response.headers().get(header::SET_COOKIE).is_none());
        assert!(remaining_code(&db.pool, account, &codes[0]).await?);
        let fresh = Guest::challenge(&app, &db.pool, lang).await?;
        let response = app.oneshot(fresh.answer(lang, &codes[0])?).await?;
        assert_eq!(response.headers()[header::LOCATION], format!("/{lang}/"));
        assert!(!remaining_code(&db.pool, account, &codes[0]).await?);
        assert_login_count(&db.pool, account, 1).await?;
        worker.close().await;
        observer.close().await;
        db.close().await?;
    }
    Ok(())
}

async fn assert_login_count(pool: &PgPool, account: uuid::Uuid, expected: i64) -> LoginTest {
    let count: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM web_sessions WHERE account_id=$1),
                (SELECT count(*) FROM audit_log WHERE actor=$1 AND action LIKE 'mfa.login.%'),
                (SELECT count(*) FROM security_events WHERE account_id=$1 AND kind='login_succeeded')",
    ).bind(account).fetch_one(pool).await?;
    assert_eq!(count, (expected, expected, expected));
    Ok(())
}

#[tokio::test]
async fn postgres_mfa_lost_response_reissues_only_the_committed_login() -> LoginTest {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let (account, codes) = enroll_browser_account(&db, &mfa).await?;
    let app = mfa_browser_app(&db.pool);
    let pending = Guest::challenge(&app, &db.pool, "pl").await?;
    let first = app.oneshot(pending.answer("pl", &codes[0])?).await?;
    let cookie = response_cookie(&first, session::COOKIE_NAME)?;
    let trusted = response_cookie(&first, TRUSTED)?;
    assert_eq!(first.headers()[header::LOCATION], "/pl/");
    assert!(!remaining_code(&db.pool, account, &codes[0]).await?);

    let pool = second_worker(&db.pool).await?;
    let app = mfa_browser_app(&pool);
    let wrong_csrf = Guest {
        cookie: pending.cookie.clone(),
        csrf: "0".repeat(64),
    };
    for request in [
        wrong_csrf.answer("pl", &codes[0])?,
        pending.answer("pl", &codes[1])?,
        pending.post("/pl/mfa/email", "")?,
        pending.password("pl")?,
    ] {
        let response = app.clone().oneshot(request).await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(response.headers().get(header::SET_COOKIE).is_none());
    }
    let retry = app
        .clone()
        .oneshot(pending.answer("pl", &codes[0])?)
        .await?;
    assert_eq!(retry.headers()[header::LOCATION], "/pl/");
    assert_eq!(response_cookie(&retry, session::COOKIE_NAME)?, cookie);
    assert_eq!(response_cookie(&retry, TRUSTED)?, trusted);
    assert_login_count(&pool, account, 1).await?;
    assert_eq!(mfa.devices(account).await?.len(), 1);

    let received = app
        .clone()
        .oneshot(
            axum::http::Request::get("/pl/mfa")
                .header(header::COOKIE, cookie)
                .body(axum::body::Body::empty())?,
        )
        .await?;
    assert_eq!(received.status(), StatusCode::OK);
    let replay = app.oneshot(pending.answer("pl", &codes[0])?).await?;
    assert_eq!(replay.status(), StatusCode::FORBIDDEN);
    assert!(replay.headers().get(header::SET_COOKIE).is_none());
    // The independent cleanup worker can retire the bounded receipt without
    // revoking the completed browser session or its audit event.
    sqlx::query("UPDATE mfa_login_retries SET expires_at=clock_timestamp()-interval '1 second'")
        .execute(&pool)
        .await?;
    oteryn_db::outbox::Cleanup::clean(&oteryn_identity::mfa::MfaCleanup { pool: pool.clone() })
        .await
        .map_err(std::io::Error::other)?;
    let receipts: i64 = sqlx::query_scalar("SELECT count(*) FROM mfa_login_retries")
        .fetch_one(&pool)
        .await?;
    assert_eq!(receipts, 0);
    assert_login_count(&pool, account, 1).await?;
    pool.close().await;
    db.close().await
}

#[tokio::test]
async fn postgres_mfa_remembered_device_rolls_back_and_recovers_lost_response() -> LoginTest {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let (account, codes) = enroll_browser_account(&db, &mfa).await?;
    let app = mfa_browser_app(&db.pool);
    let pending = Guest::challenge(&app, &db.pool, "en").await?;
    let first = app
        .clone()
        .oneshot(pending.answer("en", &codes[0])?)
        .await?;
    let trusted = response_cookie(&first, TRUSTED)?;
    let guest = Guest::login_page(&app, "en").await?;
    sqlx::query("UPDATE web_sessions SET absolute_expires_at=clock_timestamp()+interval '20 seconds',
        data=data||jsonb_build_object('old_guest_marker',true,'referral.code','invite-code') WHERE id_hash=$1")
        .bind(cookie_hash(&guest.cookie)?).execute(&db.pool).await?;
    let with_device = |guest: &Guest, device: &str| -> LoginTest<_> {
        let mut req = guest.password("en")?;
        req.headers_mut()
            .append(header::COOKIE, HeaderValue::from_str(device)?);
        Ok(req)
    };

    sqlx::query("ALTER TABLE security_events ADD CONSTRAINT refuse_login CHECK (kind<>'login_succeeded') NOT VALID")
        .execute(&db.pool).await?;
    let response = app.clone().oneshot(with_device(&guest, &trusted)?).await?;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(response.headers().get(header::SET_COOKIE).is_none());
    let existing: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM account_mfa_tokens WHERE token_hash=$1 AND purpose='trusted')",
    )
    .bind(cookie_hash(&trusted)?)
    .fetch_one(&db.pool)
    .await?;
    assert!(existing);
    assert_login_count(&db.pool, account, 1).await?;

    sqlx::query("ALTER TABLE security_events DROP CONSTRAINT refuse_login")
        .execute(&db.pool)
        .await?;
    let response = app.clone().oneshot(with_device(&guest, &trusted)?).await?;
    assert_eq!(response.headers()[header::LOCATION], "/en/");
    let cookie = response_cookie(&response, session::COOKIE_NAME)?;
    let renewed: bool = sqlx::query_scalar(
        "SELECT absolute_expires_at>clock_timestamp()+interval '5 minutes'
        AND NOT data ? 'old_guest_marker' AND data->>'referral.code'='invite-code'
        FROM web_sessions WHERE id_hash=$1",
    )
    .bind(cookie_hash(&cookie)?)
    .fetch_one(&db.pool)
    .await?;
    assert!(renewed);
    let rotated = response_cookie(&response, TRUSTED)?;
    assert_ne!(rotated, trusted);
    let wrong = app
        .clone()
        .oneshot(with_device(
            &guest,
            &format!("{TRUSTED}={}", "e".repeat(64)),
        )?)
        .await?;
    assert_eq!(wrong.status(), StatusCode::FORBIDDEN);
    let again = app.clone().oneshot(with_device(&guest, &trusted)?).await?;
    assert_eq!(response_cookie(&again, session::COOKIE_NAME)?, cookie);
    assert_eq!(response_cookie(&again, TRUSTED)?, rotated);
    assert_login_count(&db.pool, account, 2).await?;

    let fresh = Guest::login_page(&app, "en").await?;
    let mut request = with_device(&fresh, &trusted)?;
    request
        .extensions_mut()
        .insert(ConnectInfo("192.0.2.15:1234".parse::<SocketAddr>()?));
    let expired_device = app.oneshot(request).await?;
    assert_eq!(
        expired_device.headers()[header::LOCATION],
        "/en/mfa/challenge"
    );
    assert_login_count(&db.pool, account, 2).await?;
    db.close().await
}

#[derive(Debug)]
struct ExpireBrowserDuringMail {
    pool: PgPool,
    hash: Vec<u8>,
    capture: Arc<oteryn_notify::CaptureSender>,
}

impl EmailSender for ExpireBrowserDuringMail {
    fn send<'a>(&'a self, email: &'a Email) -> oteryn_notify::NotifyFuture<'a, ()> {
        Box::pin(async move {
            self.capture.send(email).await?;
            sqlx::query("UPDATE web_sessions SET absolute_expires_at=clock_timestamp()+interval '10 seconds' WHERE id_hash=$1")
                .bind(&self.hash).execute(&self.pool).await?;
            Ok(())
        })
    }
}

#[derive(Debug)]
struct SupersedeCodeDuringMail {
    app: Router,
    cookie: String,
    csrf: String,
    path: String,
    capture: Arc<oteryn_notify::CaptureSender>,
}
impl EmailSender for SupersedeCodeDuringMail {
    fn send<'a>(&'a self, email: &'a Email) -> oteryn_notify::NotifyFuture<'a, ()> {
        Box::pin(async move {
            self.capture.send(email).await?;
            let request = axum::http::Request::post(&self.path)
                .header(header::COOKIE, &self.cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .extension(ConnectInfo("192.0.2.15:1234".parse::<SocketAddr>()?))
                .body(axum::body::Body::from(format!("_csrf={}", self.csrf)))?;
            let response = self.app.clone().oneshot(request).await?;
            assert_eq!(response.status(), StatusCode::FOUND);
            assert!(
                response.headers()[header::LOCATION]
                    .to_str()?
                    .ends_with(CHALLENGE_PATH)
            );
            Ok(())
        })
    }
}

#[tokio::test]
async fn postgres_mfa_email_honors_parent_and_browser_deadlines_and_restarts() -> LoginTest {
    for (lang, deadline, expires_with) in [
        ("en", "challenge", "It expires with your sign-in request."),
        ("pl", "browser", "Kod wygasa wraz z żądaniem logowania."),
    ] {
        let db = database::Database::open()
            .await?
            .ok_or("PostgreSQL required")?;
        let mfa = Mfa::new(db.pool.clone(), [7; 32]);
        let (account, _) = enroll_browser_account(&db, &mfa).await?;
        let capture = Arc::new(oteryn_notify::CaptureSender::default());
        let app =
            mfa_browser_app(&db.pool).layer(Extension(capture.clone() as Arc<dyn EmailSender>));
        let path = format!("/{lang}/mfa/email");
        let pending = Guest::challenge(&app, &db.pool, lang).await?;
        if deadline == "challenge" {
            sqlx::query("UPDATE account_mfa_tokens SET expires_at=clock_timestamp()+interval '10 seconds' WHERE purpose='challenge' AND account_id=$1")
                .bind(account).execute(&db.pool).await?;
        } else {
            sqlx::query("UPDATE web_sessions SET absolute_expires_at=clock_timestamp()+interval '10 seconds' WHERE id_hash=$1")
                .bind(cookie_hash(&pending.cookie)?).execute(&db.pool).await?;
        }
        let response = app.clone().oneshot(pending.post(&path, "")?).await?;
        assert_eq!(
            response.headers()[header::LOCATION],
            format!("/{lang}/login")
        );
        assert!(capture.emails.lock().map_err(|_| "capture")?.is_empty());
        let issued: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM account_mfa_tokens WHERE account_id=$1 AND purpose='email'",
        )
        .bind(account)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(issued, 0);

        let pending = Guest::challenge(&app, &db.pool, lang).await?;
        let hash = cookie_hash(&pending.cookie)?;
        sqlx::query("UPDATE web_sessions SET absolute_expires_at=clock_timestamp()+interval '120 seconds' WHERE id_hash=$1")
            .bind(&hash).execute(&db.pool).await?;
        let response = app.clone().oneshot(pending.post(&path, "")?).await?;
        assert_eq!(
            response.headers()[header::LOCATION],
            format!("/{lang}{CHALLENGE_PATH}")
        );
        let code = {
            let emails = capture.emails.lock().map_err(|_| "capture")?;
            assert_eq!(emails.len(), 1);
            assert!(emails[0].text.contains(expires_with));
            let code = emails[0].text.lines().last().ok_or("email code")?;
            assert_eq!(code.len(), 64);
            code.to_owned()
        };
        let durable: bool = sqlx::query_scalar(
            "SELECT sent.expires_at=least(parent.expires_at,s.idle_expires_at,s.absolute_expires_at)
             FROM account_mfa_tokens sent JOIN account_mfa_tokens parent ON parent.token_hash=sent.parent_hash
             JOIN web_sessions s ON s.id_hash=$2 WHERE sent.token_hash=$1",
        ).bind(oteryn_identity::mfa::digest(&code)).bind(&hash).fetch_one(&db.pool).await?;
        assert!(durable);

        let observer = second_worker(&db.pool).await?;
        let delayed = Arc::new(ExpireBrowserDuringMail {
            pool: observer.clone(),
            hash,
            capture: capture.clone(),
        });
        let restarted =
            mfa_browser_app(&observer).layer(Extension(delayed as Arc<dyn EmailSender>));
        let response = restarted.oneshot(pending.post(&path, "")?).await?;
        assert_eq!(
            response.headers()[header::LOCATION],
            format!("/{lang}/login")
        );
        let previous_code: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM account_mfa_tokens WHERE token_hash=$1)",
        )
        .bind(oteryn_identity::mfa::digest(&code))
        .fetch_one(&db.pool)
        .await?;
        assert!(
            previous_code,
            "late acknowledgment retired the earlier code"
        );

        let pending = Guest::challenge(&app, &db.pool, lang).await?;
        let foreign_code = app.clone().oneshot(pending.answer(lang, &code)?).await?;
        assert_eq!(
            foreign_code.headers()[header::LOCATION],
            format!("/{lang}{CHALLENGE_PATH}")
        );
        assert_login_count(&db.pool, account, 0).await?;
        let overlap = Arc::new(SupersedeCodeDuringMail {
            app: app.clone(),
            csrf: pending.csrf.clone(),
            cookie: pending.cookie.clone(),
            path: path.clone(),
            capture: capture.clone(),
        });
        let sent = mfa_browser_app(&observer)
            .layer(Extension(overlap as Arc<dyn EmailSender>))
            .oneshot(pending.post(&path, "")?)
            .await?;
        assert_eq!(sent.status(), StatusCode::FOUND);
        assert_eq!(
            sent.headers()[header::LOCATION],
            format!("/{lang}{CHALLENGE_PATH}")
        );
        let superseded = {
            let messages = capture.emails.lock().map_err(|_| "capture")?;
            messages[messages.len() - 2]
                .text
                .lines()
                .last()
                .ok_or("superseded code")?
                .to_owned()
        };
        let still_live: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM account_mfa_tokens WHERE token_hash=$1)",
        )
        .bind(oteryn_identity::mfa::digest(&superseded))
        .fetch_one(&observer)
        .await?;
        assert!(!still_live);
        let fresh_code = capture
            .emails
            .lock()
            .map_err(|_| "capture")?
            .last()
            .and_then(|mail| mail.text.lines().last())
            .ok_or("fresh code")?
            .to_owned();
        let mut request = pending.answer(lang, &fresh_code)?;
        request
            .extensions_mut()
            .insert(ConnectInfo("192.0.2.15:1234".parse::<SocketAddr>()?));
        let response = mfa_browser_app(&observer).oneshot(request).await?;
        assert_eq!(response.headers()[header::LOCATION], format!("/{lang}/"));
        assert_login_count(&db.pool, account, 1).await?;
        observer.close().await;
        db.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn postgres_mfa_totp_counter_commits_with_login_not_with_failed_session() -> LoginTest {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let (account, _, totp) = enroll_browser_factors(&db, &mfa).await?;
    let app = mfa_browser_app(&db.pool);
    let guest = Guest::challenge(&app, &db.pool, "en").await?;
    let last_step: i64 =
        sqlx::query_scalar("SELECT last_step FROM account_mfa_totp WHERE account_id=$1")
            .bind(account)
            .fetch_one(&db.pool)
            .await?;
    let marked = u64::try_from(last_step + 1)?;
    let fresh = totp.generate(marked * 30);
    sqlx::query(
        "ALTER TABLE security_events ADD CONSTRAINT refuse_login CHECK (kind<>'login_succeeded')",
    )
    .execute(&db.pool)
    .await?;
    let response = app.clone().oneshot(guest.answer("en", &fresh)?).await?;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(response.headers().get(header::SET_COOKIE).is_none());
    let step: i64 =
        sqlx::query_scalar("SELECT last_step FROM account_mfa_totp WHERE account_id=$1")
            .bind(account)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(step, last_step);
    assert_login_count(&db.pool, account, 0).await?;

    sqlx::query("ALTER TABLE security_events DROP CONSTRAINT refuse_login")
        .execute(&db.pool)
        .await?;
    let response = app.clone().oneshot(guest.answer("en", &fresh)?).await?;
    assert_eq!(response.headers()[header::LOCATION], "/en/");
    let other = Guest::challenge(&app, &db.pool, "en").await?;
    let reused = app.oneshot(other.answer("en", &fresh)?).await?;
    assert_eq!(reused.headers()[header::LOCATION], "/en/mfa/challenge");
    assert_login_count(&db.pool, account, 1).await?;
    db.close().await
}
