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
            registration_available: false,
            csrf: String::new(),
            mode: "challenge",
            failed: true,
            recovery_notice: String::new(),
            native_query: String::new(),
            step_up: false,
            passkeys_enabled: false,
            recovery_enabled: false,
            secret: String::new(),
            codes: vec![],
            can_replace_codes: false,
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
    let secret = totp_rs::Secret::Encoded(enrollment.secret).to_bytes()?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let code = totp_rs::TOTP::new(totp_rs::Algorithm::SHA1, 6, 1, 30, secret)?.generate(now);
    let codes = mfa
        .confirm(id, "test password", &code)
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
    assert_eq!(
        response.headers().get(header::LOCATION).ok_or("location")?,
        "/en/mfa/challenge"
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
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM email_outbox WHERE account_id=$1 AND category='security'"
        )
        .bind(id)
        .fetch_one(&db.pool)
        .await?,
        1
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
    let app = oteryn_web::register::configured(configured(Router::new(), db.pool.clone()).await?);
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
    let secret = totp_rs::Secret::Encoded(enrollment.secret).to_bytes()?;
    let code =
        totp_rs::TOTP::new(totp_rs::Algorithm::SHA1, 6, 1, 30, secret)?.generate_current()?;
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
    );
    let raw = "a".repeat(64);
    let csrf = "b".repeat(64);
    let selected = uuid::Uuid::now_v7();
    let target = "/oauth/authorize?state=step-up";
    let checkout = oteryn_payments::coin::checkout_path(uuid::Uuid::now_v7());
    let data = serde_json::json!({"oauth_return": checkout,
        "native_login_attempts": [{"id": selected, "target": target, "step_up": owner}]});
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,data)
        VALUES(sha256(convert_to($1,'UTF8')),$2,$3,'native login test',now()+interval '1 hour',now()+interval '2 hours',$4)")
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
    let challenge = app
        .clone()
        .oneshot(password(&csrf, "test password")?)
        .await?;
    assert_eq!(challenge.headers()[header::LOCATION], "/en/mfa/challenge");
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
    let complete = app
        .clone()
        .oneshot(
            Request::post("/en/mfa/challenge")
                .header(header::COOKIE, challenge_cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .extension(peer)
                .body(Body::from(serde_urlencoded::to_string([
                    ("_csrf", &staged.1),
                    ("code", codes.get(1).ok_or("second recovery code")?),
                ])?))?,
        )
        .await?;
    assert_eq!(complete.headers()[header::LOCATION], target);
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

#[tokio::test]
async fn postgres_lost_enrollment_response_can_replace_recovery_codes()
-> Result<(), Box<dyn std::error::Error>> {
    if mfa_test_child(
        "postgres_lost_enrollment_response_can_replace_recovery_codes",
        true,
    )? {
        for lang in ["en", "pl"] {
            replace_after_lost_enrollment(lang).await?;
        }
    }
    Ok(())
}

async fn replace_after_lost_enrollment(lang: &str) -> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let id: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES('replace@example.test',$1,'active','en',now()) RETURNING id",
    )
    .bind(oteryn_identity::password::hash("test password")?)
    .fetch_one(&db.pool)
    .await?;
    let mfa = Mfa::new(db.pool.clone(), [7; 32]);
    let enrollment = mfa.enroll(id, "test password").await?.ok_or("enroll")?;
    let totp = totp_rs::TOTP::new(
        totp_rs::Algorithm::SHA1,
        6,
        1,
        30,
        totp_rs::Secret::Encoded(enrollment.secret).to_bytes()?,
    )?;
    let original = "a".repeat(64);
    let original_csrf = "b".repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at) VALUES(sha256($1::bytea),$2,$3,'test',now()+interval '1 hour',now()+interval '2 hours')")
        .bind(original.as_bytes()).bind(id).bind(&original_csrf).execute(&db.pool).await?;
    let original_cookie = format!("{}={original}", session::COOKIE_NAME);
    let post_form = |path: &str, cookie: &str, csrf: &str, fields: &str| {
        axum::http::Request::post(path)
            .header(header::COOKIE, cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .extension(ConnectInfo(SocketAddr::from((
                [192, 0, 2, if path.ends_with("/confirm") { 81 } else { 82 }],
                1234,
            ))))
            .body(axum::body::Body::from(format!("_csrf={csrf}&{fields}")))
    };
    let get_page = |path: &str, cookie: &str| {
        axum::http::Request::get(path)
            .header(header::COOKIE, cookie)
            .body(axum::body::Body::empty())
    };
    let initial = configured(Router::new(), db.pool.clone()).await?;
    let setup = initial
        .clone()
        .oneshot(get_page("/en/mfa", &original_cookie)?)
        .await?;
    assert!(
        !mfa_test_response_body(setup)
            .await?
            .contains("Generate new recovery codes")
    );
    let seconds = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
    };
    let elapsed = seconds()? % 30;
    if elapsed >= 27 {
        tokio::time::sleep(std::time::Duration::from_secs(30 - elapsed)).await;
    }
    let timestamp = seconds()?;
    let now = totp.generate(timestamp);
    let previous = totp.generate(timestamp - 30);
    let response = initial
        .clone()
        .oneshot(post_form(
            "/en/mfa/confirm",
            &original_cookie,
            &original_csrf,
            &format!("password=test+password&code={previous}"),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    drop(response);
    assert!(mfa.enrolled(id).await?);
    let old_session: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM web_sessions WHERE id_hash=sha256($1::bytea))",
    )
    .bind(original.as_bytes())
    .fetch_one(&db.pool)
    .await?;
    assert!(!old_session);
    let old_hashes = || {
        sqlx::query_scalar::<_, Vec<u8>>(
            "SELECT code_hash FROM account_recovery_codes WHERE account_id=$1 ORDER BY code_hash",
        )
        .bind(id)
        .fetch_all(&db.pool)
    };
    sqlx::query("UPDATE account_recovery_codes SET created_at='2025-01-01' WHERE account_id=$1")
        .bind(id)
        .execute(&db.pool)
        .await?;
    let lost = old_hashes().await?;
    assert_eq!(lost.len(), 8);
    drop(initial);

    // Reopen against the same schema with a fresh pool and router.
    let schema: String = sqlx::query_scalar("SELECT current_schema()")
        .fetch_one(&db.pool)
        .await?;
    let options = db
        .pool
        .connect_options()
        .as_ref()
        .clone()
        .options([("search_path", format!("{schema},pg_catalog"))]);
    let restarted_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await?;
    let app = configured(Router::new(), restarted_pool.clone()).await?;
    let response = app.clone().oneshot(get_page("/en/login", "")?).await?;
    let cookie = mfa_test_session_cookie(&response)?;
    let html = mfa_test_response_body(response).await?;
    let response = app
        .clone()
        .oneshot(post_form(
            "/en/login",
            &cookie,
            mfa_test_csrf(&html)?,
            "email=replace%40example.test&password=test+password",
        )?)
        .await?;
    assert_eq!(response.headers()[header::LOCATION], "/en/mfa/challenge");
    let cookie = mfa_test_session_cookie(&response)?;
    let html = mfa_test_response_body(
        app.clone()
            .oneshot(get_page("/en/mfa/challenge", &cookie)?)
            .await?,
    )
    .await?;
    let response = app
        .clone()
        .oneshot(post_form(
            "/en/mfa/challenge",
            &cookie,
            mfa_test_csrf(&html)?,
            &format!("code={now}"),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    let cookie = mfa_test_session_cookie(&response)?;

    for (lang, label) in [
        ("en", "Generate new recovery codes"),
        ("pl", "Wygeneruj nowe kody odzyskiwania"),
    ] {
        let response = app
            .clone()
            .oneshot(get_page(&format!("/{lang}/mfa"), &cookie)?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let body = mfa_test_response_body(response).await?;
        assert!(
            body.contains(&format!("method=\"post\" action=\"/{lang}/mfa\"")),
            "Recovery code replacement missing from {lang} MFA settings"
        );
        assert!(body.contains(label));
        assert!(!body.contains("<textarea"));
    }
    let stale = app
        .clone()
        .oneshot(post_form(
            "/en/mfa",
            &original_cookie,
            &original_csrf,
            "password=test+password&code=123456",
        )?)
        .await?;
    assert_eq!(stale.status(), StatusCode::FORBIDDEN);
    let csrf: String =
        sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE account_id=$1")
            .bind(id)
            .fetch_one(&db.pool)
            .await?;
    let settings_path = format!("/{lang}/mfa");
    let renew = |token: &str, password: &str, code: &str| {
        post_form(
            &settings_path,
            &cookie,
            token,
            &format!("password={password}&code={code}"),
        )
    };
    let next = totp.generate(seconds()? + 30);
    for (token, password, code, expected) in [
        ("bad", "test+password", next.as_str(), StatusCode::FORBIDDEN),
        (csrf.as_str(), "wrong", next.as_str(), StatusCode::FOUND),
        (csrf.as_str(), "test+password", "bad", StatusCode::FOUND),
        (
            csrf.as_str(),
            "test+password",
            now.as_str(),
            StatusCode::FOUND,
        ),
    ] {
        let response = app.clone().oneshot(renew(token, password, code)?).await?;
        assert_eq!(response.status(), expected);
        assert_eq!(old_hashes().await?, lost);
    }

    let other_app = configured(Router::new(), db.pool.clone()).await?;
    let (first, second) = tokio::join!(
        app.clone().oneshot(renew(&csrf, "test+password", &next)?),
        other_app.oneshot(renew(&csrf, "test+password", &next)?),
    );
    let (first, second) = (first?, second?);
    let (delivered, replay) = if first.status() == StatusCode::OK {
        (first, second)
    } else {
        (second, first)
    };
    assert_eq!(delivered.status(), StatusCode::OK);
    assert_eq!(replay.status(), StatusCode::FOUND);
    assert_eq!(replay.headers()[header::LOCATION], settings_path.as_str());
    assert_eq!(
        delivered.headers()[header::CACHE_CONTROL],
        "no-store, private"
    );
    let html = mfa_test_response_body(delivered).await?;
    let codes: Vec<_> = html
        .split("rows=\"2\">")
        .skip(1)
        .filter_map(|text| text.split_once("</textarea>").map(|(code, _)| code))
        .collect();
    assert_eq!(codes.len(), 8);
    let mut hashes: Vec<_> = codes
        .iter()
        .map(|code| oteryn_identity::mfa::digest(code))
        .collect();
    hashes.sort();
    assert_eq!(old_hashes().await?, hashes);
    assert!(hashes.iter().all(|hash| !lost.contains(hash)));
    assert!(mfa.enrolled(id).await?);
    let renewals: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE actor=$1 AND action='mfa.recovery_codes_replaced'",
    )
    .bind(id)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(renewals, 1);
    assert_eq!(
        app.clone()
            .oneshot(renew(&csrf, "test+password", &next)?)
            .await?
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );

    let raw = cookie.split_once('=').ok_or("malformed session cookie")?.1;
    let export = crate::export_http::router_with_journal_flag(
        db.pool.clone(),
        oteryn_identity::export::ExportConfig { enabled: true },
        false,
    );
    let export_request = || {
        post_form(
            &format!("/{lang}/account/privacy/export"),
            &cookie,
            &csrf,
            "",
        )
    };
    assert_eq!(
        export.clone().oneshot(export_request()?).await?.status(),
        StatusCode::FORBIDDEN
    );
    sqlx::query("UPDATE web_sessions SET sudo_until=now()+interval '5 minutes' WHERE id_hash=sha256($1::bytea)")
        .bind(raw.as_bytes()).execute(&db.pool).await?;
    let response = export.oneshot(export_request()?).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let exported: serde_json::Value =
        serde_json::from_str(&mfa_test_response_body(response).await?)?;
    let metadata: Vec<serde_json::Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object('created_at',created_at) FROM account_recovery_codes WHERE account_id=$1",
    )
    .bind(id).fetch_all(&db.pool).await?;
    assert_eq!(
        exported["account_recovery_codes"],
        serde_json::json!(metadata)
    );

    let challenge = mfa
        .begin_login(&Credentials {
            email: "replace@example.test".into(),
            password: "test password".into(),
        })
        .await?
        .ok_or("challenge")?;
    assert!(
        mfa.complete(&challenge.token, codes[0], false)
            .await?
            .is_some()
    );
    let challenge = mfa
        .begin_login(&Credentials {
            email: "replace@example.test".into(),
            password: "test password".into(),
        })
        .await?
        .ok_or("challenge")?;
    assert!(
        mfa.complete(&challenge.token, codes[0], false)
            .await?
            .is_none()
    );
    restarted_pool.close().await;
    db.close().await
}

fn mfa_test_session_cookie(response: &Response) -> Result<String, Box<dyn std::error::Error>> {
    response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter(|value| value.starts_with(session::COOKIE_NAME) && !value.contains("Max-Age=0"))
        .filter_map(|value| value.split(';').next())
        .next_back()
        .map(str::to_owned)
        .ok_or_else(|| "session cookie missing".into())
}

async fn mfa_test_response_body(response: Response) -> Result<String, Box<dyn std::error::Error>> {
    Ok(String::from_utf8(
        axum::body::to_bytes(response.into_body(), 100_000)
            .await?
            .to_vec(),
    )?)
}

fn mfa_test_csrf(html: &str) -> Result<&str, Box<dyn std::error::Error>> {
    html.split_once("name=\"_csrf\" value=\"")
        .and_then(|(_, field)| field.split_once('"'))
        .map(|(value, _)| value)
        .ok_or_else(|| "CSRF token missing".into())
}

#[tokio::test]
async fn postgres_mfa_off_hides_settings_and_refuses_replacement()
-> Result<(), Box<dyn std::error::Error>> {
    if !mfa_test_child(
        "postgres_mfa_off_hides_settings_and_refuses_replacement",
        false,
    )? {
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let app = configured(
        Router::new().route("/healthz", get(|| async {})),
        db.pool.clone(),
    )
    .await?;
    let mut registry = oteryn_ui::Registry::default();
    oteryn_identity::navigation::register(&mut registry);
    for language in [Language::En, Language::Pl] {
        let nav = registry.chrome(language.code(), "/account", oteryn_ui::Account::Anonymous);
        assert!(nav.link("account-mfa").is_none());
        assert!(nav.link("account-remembered-devices").is_none());
        for method in ["GET", "POST"] {
            let response = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .method(method)
                        .uri(format!("/{}/mfa", language.code()))
                        .body(axum::body::Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }
    }
    let response = app
        .oneshot(axum::http::Request::get("/healthz").body(axum::body::Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    db.close().await
}

// Process-local flags let the test use the production composition in both modes.
fn mfa_test_child(name: &str, enabled: bool) -> Result<bool, Box<dyn std::error::Error>> {
    const CHILD: &str = "OTERYN_R4_MFA_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return Ok(true);
    }
    let output = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            &format!("mfa_http::tests::{name}"),
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env("OTERYN_ACCOUNT_LOGIN", "true")
        .env("OTERYN_ACCOUNT_MFA", enabled.to_string())
        .env("OTERYN_MFA_KEY", "07".repeat(32))
        .env_remove("OTERYN_PUBLIC_ORIGIN")
        .output()?;
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    Ok(false)
}
