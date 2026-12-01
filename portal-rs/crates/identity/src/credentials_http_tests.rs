use super::*;
use axum::extract::ConnectInfo;
use axum::{
    body::Body,
    http::{Request, header},
};
use std::net::SocketAddr;
use tower::ServiceExt;
#[path = "credentials_test_db.rs"]
mod database;
fn request(
    method: &str,
    path: &str,
    cookie: &str,
    csrf: &str,
    body: &str,
) -> Result<Request<Body>, Box<dyn std::error::Error>> {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header("x-csrf-token", csrf)
        .body(Body::from(body.to_owned()))?;
    request
        .extensions_mut()
        .insert(ConnectInfo("192.0.2.4:1234".parse::<SocketAddr>()?));
    Ok(request)
}
#[tokio::test]
async fn security_landing_preserves_the_language() {
    for (lang, target) in [
        (Language::Pl, "/pl/password/change"),
        (Language::En, "/en/password/change"),
    ] {
        let response = security_landing(Extension(lang)).await.into_response();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], target);
    }
}

/// Cache a complete range for `password` so the change makes no range request.
async fn cache_range(
    pool: &sqlx::PgPool,
    password: &str,
    breached: bool,
) -> Result<(), sqlx::Error> {
    let digest = oteryn_identity::breach::sha1_hex(password);
    let suffixes: Vec<&str> = if breached {
        vec![&digest[5..]]
    } else {
        Vec::new()
    };
    sqlx::query("INSERT INTO registration_password_ranges(prefix,suffixes,expires_at,complete,complete_xact) VALUES($1,$2,now()+interval '1 hour',true,pg_current_xact_id()) ON CONFLICT(prefix) DO UPDATE SET suffixes=$2,expires_at=now()+interval '1 hour',complete=true,complete_xact=pg_current_xact_id()")
        .bind(&digest[..5])
        .bind(suffixes)
        .execute(pool)
        .await?;
    Ok(())
}
#[tokio::test]
async fn postgres_sudo_rotation_csrf_refusal_and_expiry() -> Result<(), Box<dyn std::error::Error>>
{
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let pool = db.pool.clone();
    cache_range(&pool, "next password", false).await?;
    cache_range(&pool, "breached password", true).await?;
    let password = oteryn_identity::password::hash("test password")?;
    let id:uuid::Uuid=sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'active','en',now()) RETURNING id").bind(format!("{}@example.test",uuid::Uuid::now_v7())).bind(password).fetch_one(&pool).await?;
    let raw = "a".repeat(64);
    let csrf = "b".repeat(64);
    let hash = Sha256::digest(raw.as_bytes()).to_vec();
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at) VALUES($1,$2,$3,'test',now()+interval '1 hour',now()+interval '1 day')").bind(&hash).bind(id).bind(&csrf).execute(&pool).await?;
    let mut service = Credentials {
        pool: pool.clone(),
        enabled: true,
        revoker: Arc::new(credentials::UnavailableRevoker),
        notifications: Arc::new(oteryn_notify::Notifications {
            pool: pool.clone(),
            accounts: Arc::new(AccountState(Accounts { pool: pool.clone() })),
            unsubscribe: oteryn_notify::Unsubscribe::new(
                vec![7; 32],
                "https://example.test/unsubscribe".into(),
            )
            .map_err(|e| e.to_string())?,
        }),
    };
    let cookie = format!("{}={raw}", session::COOKIE_NAME);
    let disabled = router(
        Credentials {
            enabled: false,
            ..service.clone()
        },
        false,
        false,
    );
    for prefix in ["", "/pl", "/en"] {
        let path = format!("{prefix}/account/security/native-devices");
        for method in ["GET", "POST"] {
            let response = disabled
                .clone()
                .oneshot(request(method, &path, &cookie, &csrf, "")?)
                .await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }
    }
    let app = router(service.clone(), false, false);
    assert_eq!(
        app.clone()
            .oneshot(request("POST", "/en/account/sudo", &cookie, &csrf, "")?)
            .await?
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let malformed = "/en/account/sudo?return_to=https%3A%2F%2Fexample.invalid";
    for method in ["GET", "POST"] {
        let response = app
            .clone()
            .oneshot(request(
                method,
                malformed,
                &cookie,
                &csrf,
                "current_password=test+password",
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(service.require_sudo(&hash).await?, None);
    }
    assert_eq!(
        app.clone()
            .oneshot(request(
                "POST",
                "/en/account/sudo?return_to=export",
                &cookie,
                "",
                "current_password=test+password"
            )?)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        app.clone()
            .oneshot(request(
                "POST",
                "/en/account/sudo?return_to=export",
                &cookie,
                &csrf,
                "current_password=wrong"
            )?)
            .await?
            .status(),
        StatusCode::FOUND
    );
    let response = app
        .clone()
        .oneshot(request("GET", "/en/password/change", &cookie, "", "")?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(
        axum::body::to_bytes(response.into_body(), 20000)
            .await?
            .to_vec(),
    )?;
    assert!(html.contains("Change password"));
    assert!(html.contains("name=\"_csrf\""));
    let mut rotated = cookie;
    let mut hash = hash;
    let mut next_csrf = csrf.clone();
    for (path, destination) in [
        ("/en/account/sudo", "/en/account/security"),
        ("/pl/account/sudo", "/pl/account/security"),
        (
            "/en/account/sudo?return_to=export",
            "/en/account/privacy/export",
        ),
    ] {
        let response = app
            .clone()
            .oneshot(request(
                "POST",
                path,
                &rotated,
                &next_csrf,
                "current_password=test+password",
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(response.headers()[header::LOCATION], destination);
        let new_cookie = response
            .headers()
            .get(header::SET_COOKIE)
            .ok_or("missing cookie")?
            .to_str()?
            .split(';')
            .next()
            .ok_or("missing cookie")?
            .to_owned();
        assert_ne!(new_cookie, rotated);
        assert_eq!(service.require_sudo(&hash).await?, None);
        rotated = new_cookie;
        let raw = rotated.split_once('=').ok_or("invalid cookie")?.1;
        hash = Sha256::digest(raw.as_bytes()).to_vec();
        assert_eq!(service.require_sudo(&hash).await?, Some(id));
        let new_csrf: String =
            sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=$1")
                .bind(&hash)
                .fetch_one(&pool)
                .await?;
        assert_ne!(new_csrf, next_csrf);
        next_csrf = new_csrf;
    }
    assert_eq!(app.clone().oneshot(request("POST","/en/password/change",&rotated,&next_csrf,"current_password=test+password&password=next+password&password_confirmation=next+password")?).await?.status(),StatusCode::SERVICE_UNAVAILABLE);
    sqlx::query("UPDATE web_sessions SET sudo_until=now() WHERE id_hash=$1")
        .bind(&hash)
        .execute(&pool)
        .await?;
    assert_eq!(service.require_sudo(&hash).await?, None);
    // Advance explicitly to a fresh, frozen bucket before filling its quota.
    let window = NamedPolicy::IdentitySecurityMutation.window_seconds();
    sqlx::query("UPDATE audit_rate_clock SET instant=instant+$1::bigint*interval '1 second'")
        .bind(window)
        .execute(&pool)
        .await?;
    for _ in 0..10 {
        let response = app
            .clone()
            .oneshot(request(
                "POST",
                "/en/account/sudo",
                &rotated,
                &next_csrf,
                "current_password=wrong",
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::FOUND);
    }
    assert_eq!(
        app.oneshot(request(
            "POST",
            "/en/account/sudo",
            &rotated,
            &next_csrf,
            "current_password=test+password"
        )?)
        .await?
        .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    service.revoker = Arc::new(TestRevoker);
    let success = router(service, false, false);
    // A breached new password is refused with its own message and changes nothing.
    let response = success.clone().oneshot(request("POST","/en/password/change",&rotated,&next_csrf,"current_password=test+password&password=breached+password&password_confirmation=breached+password")?).await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        response
            .headers()
            .get(header::LOCATION)
            .ok_or("missing redirect")?,
        "/en/password/change"
    );
    let response = success
        .clone()
        .oneshot(request("GET", "/en/password/change", &rotated, "", "")?)
        .await?;
    let html = String::from_utf8(
        axum::body::to_bytes(response.into_body(), 20000)
            .await?
            .to_vec(),
    )?;
    assert!(html.contains("This new password appears in known data breaches."));
    let stored: String = sqlx::query_scalar("SELECT password_hash FROM accounts WHERE id=$1")
        .bind(id)
        .fetch_one(&pool)
        .await?;
    assert!(oteryn_identity::password::verify("test password", &stored));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id=$1")
        .bind(id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 1);
    let second: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'active','en',now()) RETURNING id",
    )
    .bind(format!("{}@example.test", uuid::Uuid::now_v7()))
    .bind(&stored)
    .fetch_one(&pool)
    .await?;
    let second_raw = "c".repeat(64);
    let second_cookie = format!("{}={second_raw}", session::COOKIE_NAME);
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at) VALUES($1,$2,$3,'test',now()+interval '1 hour',now()+interval '1 day')",
    )
    .bind(Sha256::digest(second_raw.as_bytes()).to_vec())
    .bind(second)
    .bind(&csrf)
    .execute(&pool)
    .await?;
    for (method, account, cookie, token, status) in [
        ("POST", id, &rotated, &next_csrf, StatusCode::FOUND),
        ("PUT", second, &second_cookie, &csrf, StatusCode::SEE_OTHER),
    ] {
        let response = success
            .clone()
            .oneshot(request(
                method,
                "/en/password/change",
                cookie,
                token,
                "current_password=test+password&password=next+password&password_confirmation=next+password",
            )?)
            .await?;
        assert_eq!(response.status(), status);
        assert_eq!(
            response
                .headers()
                .get(header::LOCATION)
                .ok_or("missing redirect")?,
            "/login"
        );
        assert!(
            response
                .headers()
                .get(header::SET_COOKIE)
                .ok_or("missing cleared cookie")?
                .to_str()?
                .contains("Max-Age=0")
        );
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id=$1")
                .bind(account)
                .fetch_one(&pool)
                .await?;
        assert_eq!(count, 0);
    }
    db.close().await?;
    Ok(())
}

// Test-only seam: no OAuth or device modules are registered in this HTTP harness.
struct TestRevoker;
impl credentials::AuthorizationRevoker for TestRevoker {
    fn revoke<'a>(
        &'a self,
        _: &'a mut sqlx::Transaction<'_, sqlx::Postgres>,
        _: uuid::Uuid,
    ) -> credentials::EffectFuture<'a> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn audit02_sudo_uses_one_connection_and_preserves_retry_after()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let path: String = sqlx::query_scalar("SHOW search_path")
        .fetch_one(&db.pool)
        .await?;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(2))
        .after_connect(move |conn, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(path)
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect_with((*db.pool.connect_options()).clone())
        .await?;
    let id: uuid::Uuid = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES('sudo-audit@example.test',$1,'active','en',now()) RETURNING id").bind(oteryn_identity::password::hash("test password")?).fetch_one(&pool).await?;
    let raw = "a".repeat(64);
    let csrf = "b".repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at) VALUES($1,$2,$3,'audit',now()+interval '1 hour',now()+interval '1 day')").bind(Sha256::digest(raw.as_bytes()).to_vec()).bind(id).bind(&csrf).execute(&pool).await?;
    let service = Credentials {
        pool: pool.clone(),
        enabled: true,
        revoker: Arc::new(credentials::TransactionalRevoker),
        notifications: Arc::new(
            oteryn_identity::sessions::security_notifications(pool.clone())
                .map_err(|e| e.to_string())?,
        ),
    };
    let app = router(service, false, false);
    let cookie = format!("{}={raw}", session::COOKIE_NAME);
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        app.clone().oneshot(request(
            "POST",
            "/en/account/sudo",
            &cookie,
            &csrf,
            "current_password=test+password",
        )?),
    )
    .await??;
    assert_eq!(response.status(), StatusCode::FOUND);
    let cookie = response
        .headers()
        .get(header::SET_COOKIE)
        .ok_or("cookie")?
        .to_str()?
        .split(';')
        .next()
        .ok_or("cookie")?
        .to_owned();
    let hash = Sha256::digest(cookie.split_once('=').ok_or("cookie")?.1.as_bytes()).to_vec();
    let csrf: String = sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=$1")
        .bind(hash)
        .fetch_one(&pool)
        .await?;
    // Charge the same source/account policy to its boundary, then assert the real route.
    let mut keys = Keys::source("192.0.2.4".parse()?);
    keys.account = Some(id.to_string());
    let limiter = RateLimiter::new(pool.clone());
    for _ in 1..NamedPolicy::IdentitySecurityMutation.limit() {
        limiter
            .check(NamedPolicy::IdentitySecurityMutation, &[keys.clone()])
            .await
            .map_err(|_| "limiter")?;
    }
    let response = app
        .oneshot(request(
            "POST",
            "/en/account/sudo",
            &cookie,
            &csrf,
            "current_password=test+password",
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(
        response
            .headers()
            .get(header::RETRY_AFTER)
            .ok_or("retry")?
            .to_str()?
            .parse::<u64>()?
            > 0
    );
    pool.close().await;
    db.close().await
}

#[tokio::test]
async fn audit02_sudo_succeeds_when_sixteen_requests_fill_pool()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let path: String = sqlx::query_scalar("SHOW search_path")
        .fetch_one(&db.pool)
        .await?;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(16)
        .acquire_timeout(std::time::Duration::from_secs(3))
        .after_connect(move |conn, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(path)
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect_with((*db.pool.connect_options()).clone())
        .await?;
    let service = Credentials {
        pool: pool.clone(),
        enabled: true,
        revoker: Arc::new(credentials::TransactionalRevoker),
        notifications: Arc::new(
            oteryn_identity::sessions::security_notifications(pool.clone())
                .map_err(|e| e.to_string())?,
        ),
    };
    let app = router(service, false, false);
    let password = oteryn_identity::password::hash("test password")?;
    let mut requests = Vec::new();
    for n in 1..=16 {
        let id:uuid::Uuid=sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'active','en',now()) RETURNING id").bind(format!("sudo-{n}@example.test")).bind(&password).fetch_one(&pool).await?;
        let raw = format!("{n:064x}");
        let csrf = "c".repeat(64);
        sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at) VALUES($1,$2,$3,'audit',now()+interval '1 hour',now()+interval '1 day')").bind(Sha256::digest(raw.as_bytes()).to_vec()).bind(id).bind(&csrf).execute(&pool).await?;
        requests.push(request(
            "POST",
            "/en/account/sudo",
            &format!("{}={raw}", session::COOKIE_NAME),
            &csrf,
            "current_password=test+password",
        )?);
    }
    let barrier = Arc::new(tokio::sync::Barrier::new(16));
    let mut tasks = Vec::new();
    for request in requests {
        let app = app.clone();
        let barrier = barrier.clone();
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            app.oneshot(request).await
        }));
    }
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        for task in tasks {
            assert_eq!(task.await??.status(), StatusCode::FOUND);
        }
        Ok::<_, Box<dyn std::error::Error>>(())
    })
    .await??;
    pool.close().await;
    db.close().await
}

#[tokio::test]
async fn audit3_sudo_trusted_proxy_shares_client_security_budget()
-> Result<(), Box<dyn std::error::Error>> {
    let started = std::time::Instant::now();
    let db = database::Database::open()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL is required for this regression")?;
    let id: uuid::Uuid = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES('proxy-audit@example.test',$1,'active','en',now()) RETURNING id").bind(oteryn_identity::password::hash("test password")?).fetch_one(&db.pool).await?;
    let raw = "a".repeat(64);
    let csrf = "b".repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at) VALUES($1,$2,$3,'audit',now()+interval '1 hour',now()+interval '1 day')").bind(Sha256::digest(raw.as_bytes()).to_vec()).bind(id).bind(&csrf).execute(&db.pool).await?;
    let service = Credentials {
        pool: db.pool.clone(),
        enabled: true,
        revoker: Arc::new(credentials::TransactionalRevoker),
        notifications: Arc::new(
            oteryn_identity::sessions::security_notifications(db.pool.clone())
                .map_err(|e| e.to_string())?,
        ),
    };
    let mut limiter = RateLimiter::new(db.pool.clone());
    limiter.trusted_proxies = oteryn_web::ratelimit::TrustedProxies::parse("192.0.2.4")
        .map_err(|_| "proxy configuration")?;
    let mut keys = Keys::source("203.0.113.72".parse()?);
    keys.account = Some(id.to_string());
    // Fill adjacent fixed windows so dispatch cannot race a window rollover.
    for policy in [
        NamedPolicy::IdentitySecurityMutation,
        NamedPolicy::IdentityPasswordChange,
    ] {
        limiter
            .check(policy, &[keys.clone()])
            .await
            .map_err(|_| "charge")?;
    }
    sqlx::query("UPDATE web_rate_limits SET count=100000")
        .execute(&db.pool)
        .await?;
    sqlx::query("INSERT INTO web_rate_limits(limiter_name,key_hash,window_start,count) SELECT limiter_name,key_hash,window_start+interval '60 seconds',count FROM web_rate_limits ON CONFLICT DO NOTHING").execute(&db.pool).await?;
    let app = router(service, false, false).layer(Extension(limiter));
    for (method, path, body) in [
        ("POST", "/en/account/sudo", "current_password=wrong"),
        ("POST", "/en/password/change", "current_password=wrong"),
        ("PUT", "/en/password/change", "current_password=wrong"),
        (
            "POST",
            "/en/account/security/native-devices",
            "family=invalid",
        ),
    ] {
        let mut req = request(
            method,
            path,
            &format!("{}={raw}", session::COOKIE_NAME),
            &csrf,
            body,
        )?;
        req.headers_mut()
            .insert("x-forwarded-for", "203.0.113.72".parse()?);
        assert_eq!(
            app.clone().oneshot(req).await?.status(),
            StatusCode::TOO_MANY_REQUESTS
        );
    }
    db.close().await?;
    eprintln!(
        "PG audit3_sudo_trusted_proxy_shares_client_security_budget: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn closure_sudo_works_without_credentials_for_intake_and_pending_cancellation()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::account_lifecycle_http;
    use oteryn_identity::termination::{self, Terminations};

    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let mut service = configured_service(pool.clone()).ok_or("credentials service unavailable")?;
    service.enabled = false;
    let csrf = "b".repeat(64);

    for (intake, lang) in [(true, "en"), (false, "en"), (true, "pl"), (false, "pl")] {
        let closure_path = format!("/{lang}/account/privacy/delete");
        let sudo_path = format!("/{lang}/account/sudo?return_to=closure");
        let (closure_path, sudo_path) = (closure_path.as_str(), sudo_path.as_str());
        let account: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
             VALUES($1,$2,'active',$3,now()) RETURNING id",
        )
        .bind(format!("closure-sudo-{intake}-{lang}@example.test"))
        .bind(oteryn_identity::password::hash("test password")?)
        .bind(lang)
        .fetch_one(pool)
        .await?;
        let raw = oteryn_identity::mfa::random_token()?;
        let hash = Sha256::digest(raw.as_bytes()).to_vec();
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at)
             VALUES($1,$2,$3,'closure sudo',now()+interval '1 hour',now()+interval '1 day')",
        )
        .bind(&hash)
        .bind(account)
        .bind(&csrf)
        .execute(pool)
        .await?;
        let cookie = format!("{}={raw}", session::COOKIE_NAME);
        let terminations = Terminations::new(
            pool.clone(),
            termination::Config {
                enabled: intake,
                ..Default::default()
            },
            Arc::new(account_lifecycle_http::TerminationBoundary),
        )?;
        let app = router(service.clone(), intake, intake).merge(account_lifecycle_http::router(
            pool.clone(),
            terminations.clone(),
            intake,
        ));

        if !intake {
            let csrf_only = format!("_csrf={csrf}");
            let rate_limit_count = "SELECT coalesce(sum(count), 0)::bigint FROM web_rate_limits";
            let before: i64 = sqlx::query_scalar(rate_limit_count).fetch_one(pool).await?;
            for path in ["/account/sudo", "/en/account/sudo", "/pl/account/sudo"] {
                let mut submission = request("POST", path, &cookie, "", &csrf_only)?;
                submission.headers_mut().remove("x-csrf-token");
                let response = app.clone().oneshot(submission).await?;
                assert_eq!(response.status(), StatusCode::NOT_FOUND, "POST {path}");
            }
            let after: i64 = sqlx::query_scalar(rate_limit_count).fetch_one(pool).await?;
            assert_eq!(after, before, "disabled sudo POSTs charged the limiter");
            for (method, path, body) in [
                ("GET", closure_path, ""),
                ("GET", sudo_path, ""),
                ("POST", sudo_path, ""),
                ("POST", sudo_path, "current_password=test+password"),
            ] {
                let response = app
                    .clone()
                    .oneshot(request(method, path, &cookie, &csrf, body)?)
                    .await?;
                assert_eq!(response.status(), StatusCode::NOT_FOUND, "{method} {path}");
            }
            sqlx::query(
                "INSERT INTO account_terminations(account_id,created_at,scheduled_for)
                 VALUES($1,now()-interval '1 day',now()+interval '7 days')",
            )
            .bind(account)
            .execute(pool)
            .await?;
        }

        let response = app
            .clone()
            .oneshot(request("GET", sudo_path, &cookie, &csrf, "")?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK, "closure sudo GET");

        let page = app
            .clone()
            .oneshot(request("GET", closure_path, &cookie, &csrf, "")?)
            .await?;
        assert_eq!(page.status(), StatusCode::OK);
        let html = axum::body::to_bytes(page.into_body(), 65536).await?;
        assert!(std::str::from_utf8(&html)?.contains(&format!("href=\"{sudo_path}\"")));

        for (method, path, proof, body, expected) in [
            (
                "GET",
                "/en/password/change",
                csrf.as_str(),
                "",
                StatusCode::NOT_FOUND,
            ),
            (
                "GET",
                "/en/account/sudo?return_to=export",
                csrf.as_str(),
                "",
                StatusCode::NOT_FOUND,
            ),
            (
                "POST",
                "/en/account/sudo?return_to=export",
                csrf.as_str(),
                "current_password=test+password",
                StatusCode::NOT_FOUND,
            ),
            (
                "POST",
                sudo_path,
                "",
                "current_password=test+password",
                StatusCode::FORBIDDEN,
            ),
            (
                "POST",
                sudo_path,
                csrf.as_str(),
                "",
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                "POST",
                sudo_path,
                csrf.as_str(),
                "current_password=wrong",
                StatusCode::FOUND,
            ),
        ] {
            let response = app
                .clone()
                .oneshot(request(method, path, &cookie, proof, body)?)
                .await?;
            assert_eq!(response.status(), expected, "{method} {path}");
            if body == "current_password=wrong" {
                assert_eq!(response.headers()[header::LOCATION], sudo_path);
            }
        }

        let unconfirmed: bool =
            sqlx::query_scalar("SELECT sudo_until IS NULL FROM web_sessions WHERE id_hash=$1")
                .bind(&hash)
                .fetch_one(pool)
                .await?;
        assert!(unconfirmed);
        let response = app
            .clone()
            .oneshot(request(
                "POST",
                sudo_path,
                &cookie,
                &csrf,
                "current_password=test+password",
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(response.headers()[header::LOCATION], closure_path);
        let (confirmed, next_csrf): (bool, String) = sqlx::query_as(
            "SELECT sudo_until>clock_timestamp() AND id_hash<>$2, csrf_token
             FROM web_sessions WHERE account_id=$1",
        )
        .bind(account)
        .bind(&hash)
        .fetch_one(pool)
        .await?;
        assert!(confirmed);
        assert_ne!(next_csrf, csrf);
        let replay = app
            .clone()
            .oneshot(request(
                "POST",
                sudo_path,
                &cookie,
                &csrf,
                "current_password=test+password",
            )?)
            .await?;
        assert_eq!(replay.status(), StatusCode::FORBIDDEN);
        let confirmations: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM credential_security_events
             WHERE account_id=$1 AND kind='sudo_confirmed'",
        )
        .bind(account)
        .fetch_one(pool)
        .await?;
        assert_eq!(confirmations, 1);
        if !intake {
            let rotated = response.headers()[header::SET_COOKIE]
                .to_str()?
                .split(';')
                .next()
                .ok_or("missing rotated session cookie")?;
            let mut cancellation = request(
                "POST",
                &format!("{closure_path}/cancel"),
                rotated,
                "",
                &format!("_csrf={next_csrf}&current_password=test+password"),
            )?;
            cancellation.headers_mut().remove("x-csrf-token");
            let response = app.oneshot(cancellation).await?;
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            assert!(!terminations.has_pending(account).await?);
        }
    }
    db.close().await
}

struct ClosureBrowser<'a> {
    pool: &'a sqlx::PgPool,
    lang: &'a str,
    owner: uuid::Uuid,
    cookie: String,
    csrf: String,
}

#[derive(Debug, PartialEq, Eq)]
struct ClosureSecurityState {
    quota: i64,
    confirmations: i64,
    sessions: Vec<Vec<u8>>,
}

impl<'a> ClosureBrowser<'a> {
    async fn new(pool: &'a sqlx::PgPool, lang: &'a str) -> TestResult<Self> {
        let owner = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
             VALUES($1,$2,'active',$3,now()) RETURNING id",
        )
        .bind(format!("closure-browser-{lang}@example.test"))
        .bind(oteryn_identity::password::hash("test password")?)
        .bind(lang)
        .fetch_one(pool)
        .await?;
        let mut browser = Self {
            pool,
            lang,
            owner,
            cookie: String::new(),
            csrf: String::new(),
        };
        browser.sign_in().await?;
        Ok(browser)
    }

    async fn sign_in(&mut self) -> TestResult {
        let raw = oteryn_identity::mfa::random_token()?;
        self.csrf = oteryn_identity::mfa::random_token()?;
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at)
             VALUES($1,$2,$3,'closure browser',now()+interval '1 hour',now()+interval '1 day')",
        )
        .bind(Sha256::digest(raw.as_bytes()).to_vec())
        .bind(self.owner)
        .bind(&self.csrf)
        .execute(self.pool)
        .await?;
        self.cookie = format!("{}={raw}", session::COOKIE_NAME);
        Ok(())
    }

    async fn send(
        &self,
        app: &Router,
        method: &str,
        path: &str,
        fields: &str,
    ) -> TestResult<Response> {
        let mut submission = request(
            method,
            &format!("/{}/{path}", self.lang),
            &self.cookie,
            "",
            &format!("_csrf={}{fields}", self.csrf),
        )?;
        submission.headers_mut().remove("x-csrf-token");
        Ok(app.clone().oneshot(submission).await?)
    }

    async fn adopt_rotation(&mut self, response: &Response) -> TestResult {
        self.cookie = response.headers()[header::SET_COOKIE]
            .to_str()?
            .split(';')
            .next()
            .ok_or("missing rotated cookie")?
            .to_owned();
        self.csrf = sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE account_id=$1")
            .bind(self.owner)
            .fetch_one(self.pool)
            .await?;
        Ok(())
    }

    async fn durable_state(&self) -> TestResult<ClosureSecurityState> {
        let quota = sqlx::query_scalar(
            "SELECT coalesce(sum(count),0)::bigint FROM web_rate_limits
             WHERE limiter_name='identity-security-mutation'",
        )
        .fetch_one(self.pool)
        .await?;
        let confirmations = sqlx::query_scalar(
            "SELECT count(*) FROM credential_security_events WHERE account_id=$1 AND kind='sudo_confirmed'",
        )
        .bind(self.owner)
        .fetch_one(self.pool)
        .await?;
        let sessions = sqlx::query_scalar(
            "SELECT id_hash FROM web_sessions WHERE account_id=$1 ORDER BY id_hash",
        )
        .bind(self.owner)
        .fetch_all(self.pool)
        .await?;
        Ok(ClosureSecurityState {
            quota,
            confirmations,
            sessions,
        })
    }
}

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const CLOSURE: &str = "account/privacy/delete";
const CANCEL: &str = "account/privacy/delete/cancel";
const CLOSURE_SUDO: &str = "account/sudo?return_to=closure";
const PASSWORD: &str = "&current_password=test+password";

fn closure_services(
    pool: &sqlx::PgPool,
    intake: bool,
    game: bool,
) -> TestResult<oteryn_identity::termination::Terminations> {
    use crate::account_lifecycle_http::TerminationBoundary;
    use oteryn_identity::termination::{self, game_closure::runtime};
    let local = Arc::new(TerminationBoundary);
    let config = runtime::Config::load(|key| match key {
        "PORTAL_ACCOUNT_CLOSURE_ENABLED" => Some(game.to_string()),
        "PORTAL_ACCOUNT_CLOSURE_RECOVERY_GENERATION" => Some("3".into()),
        _ => None,
    })?;
    let boundary: Arc<dyn termination::Boundary> = match config.boundary(local.clone(), true)? {
        Some(boundary) => boundary,
        None => local,
    };
    Ok(termination::Terminations::new(
        pool.clone(),
        termination::Config {
            enabled: intake,
            ..Default::default()
        },
        boundary,
    )?)
}

fn closure_app(
    pool: &sqlx::PgPool,
    intake: bool,
    game: bool,
    credentials: bool,
) -> TestResult<Router> {
    let mut service = configured_service(pool.clone()).ok_or("credentials service unavailable")?;
    service.enabled = credentials;
    Ok(
        router(service, intake, game).merge(crate::account_lifecycle_http::router(
            pool.clone(),
            closure_services(pool, intake, game)?,
            game,
        )),
    )
}

#[tokio::test]
async fn disabled_closure_sudo_leaves_shared_quota_untouched() -> TestResult {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let browser = ClosureBrowser::new(&db.pool, "en").await?;
    let disabled = closure_app(&db.pool, false, false, false)?;
    let before = browser.durable_state().await?;
    for fields in ["", PASSWORD] {
        let response = browser
            .send(&disabled, "POST", CLOSURE_SUDO, fields)
            .await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    assert_eq!(browser.durable_state().await?, before);

    let policy = NamedPolicy::IdentitySecurityMutation;
    let limiter = RateLimiter::new(db.pool.clone());
    let mut keys = Keys::source("192.0.2.4".parse()?);
    keys.account = Some(browser.owner.to_string());
    for _ in 0..policy.limit() {
        limiter.check(policy, std::slice::from_ref(&keys)).await?;
    }
    let exhausted = browser.durable_state().await?;
    let response = browser
        .send(&disabled, "POST", CLOSURE_SUDO, PASSWORD)
        .await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(browser.durable_state().await?, exhausted);
    let enabled = closure_app(&db.pool, false, false, true)?;
    let response = browser
        .send(&enabled, "POST", "account/sudo", PASSWORD)
        .await?;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(response.headers().contains_key(header::RETRY_AFTER));
    db.close().await
}

#[tokio::test]
async fn malformed_eligible_closure_sudo_leaves_quota_for_confirmation() -> TestResult {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    for (lang, intake) in [("en", true), ("pl", false)] {
        let browser = ClosureBrowser::new(&db.pool, lang).await?;
        if !intake {
            sqlx::query(
                "INSERT INTO account_terminations(account_id,created_at,scheduled_for)
                 VALUES($1,now()-interval '15 days',now()-interval '1 day')",
            )
            .bind(browser.owner)
            .execute(&db.pool)
            .await?;
        }
        let app = closure_app(&db.pool, intake, intake, false)?;
        let before = browser.durable_state().await?;
        for _ in 0..=NamedPolicy::IdentitySecurityMutation.limit() {
            let response = browser.send(&app, "POST", CLOSURE_SUDO, "").await?;
            assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        }
        assert_eq!(browser.durable_state().await?, before);
        let response = browser.send(&app, "POST", CLOSURE_SUDO, PASSWORD).await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        let after = browser.durable_state().await?;
        assert_eq!(after.quota, before.quota + 1);
        assert_eq!(after.confirmations, 1);
        assert_ne!(after.sessions, before.sessions);
    }
    db.close().await
}

#[tokio::test]
async fn closure_sudo_and_cancel_follow_worker_close_across_rollback() -> TestResult {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let mut browser = ClosureBrowser::new(&db.pool, "en").await?;
    let intake = closure_app(&db.pool, true, true, false)?;
    let confirmed = browser
        .send(&intake, "POST", CLOSURE_SUDO, PASSWORD)
        .await?;
    assert_eq!(confirmed.status(), StatusCode::FOUND);
    browser.adopt_rotation(&confirmed).await?;
    let bad_request = browser.send(&intake, "POST", CLOSURE, PASSWORD).await?;
    assert_eq!(bad_request.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let accepted = browser
        .send(
            &intake,
            "POST",
            CLOSURE,
            &format!("{PASSWORD}&confirmation=TERMINATE"),
        )
        .await?;
    assert_eq!(accepted.status(), StatusCode::SEE_OTHER);
    let termination: uuid::Uuid = sqlx::query_scalar(
        "UPDATE account_terminations SET created_at=now()-interval '15 days',
             scheduled_for=now()-interval '1 day' WHERE account_id=$1 RETURNING id",
    )
    .bind(browser.owner)
    .fetch_one(&db.pool)
    .await?;
    browser.sign_in().await?;

    let paused_intake = closure_app(&db.pool, false, true, false)?;
    let tab = browser
        .send(&paused_intake, "GET", CLOSURE_SUDO, "")
        .await?;
    assert_eq!(tab.status(), StatusCode::OK);
    let worker = closure_services(&db.pool, true, true)?;
    let rolled_back = closure_app(&db.pool, false, false, false)?;
    let mut hold = db.pool.begin().await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(browser.owner)
        .execute(&mut *hold)
        .await?;
    let before_race = browser.durable_state().await?;
    let issue = worker.run_worker(10);
    let submit = async {
        wait_for_account_lock(&db.pool, "SELECT * FROM accounts WHERE id=%FOR UPDATE").await?;
        browser
            .send(&rolled_back, "POST", CLOSURE_SUDO, PASSWORD)
            .await
    };
    let release = async {
        let blocked =
            wait_for_account_lock(&db.pool, "SELECT a.id,a.password_hash%FOR UPDATE OF a").await;
        hold.commit().await?;
        blocked
    };
    let (issued, stale, released) = tokio::join!(issue, submit, release);
    released?;
    issued?;
    assert_eq!(stale?.status(), StatusCode::NOT_FOUND);
    let after_race = browser.durable_state().await?;
    assert_eq!(after_race.confirmations, before_race.confirmations);
    assert_eq!(after_race.sessions, before_race.sessions);
    let close_operation = || async {
        sqlx::query_scalar::<_, uuid::Uuid>(
            "SELECT close_operation_id FROM plat3_closure_work WHERE termination_id=$1",
        )
        .bind(termination)
        .fetch_one(&db.pool)
        .await
    };
    let issued = close_operation().await?;
    worker.run_worker(10).await?;
    assert_eq!(close_operation().await?, issued);

    let page = browser.send(&rolled_back, "GET", CLOSURE, "").await?;
    assert_eq!(page.status(), StatusCode::OK);
    let html = axum::body::to_bytes(page.into_body(), 65536).await?;
    let html = std::str::from_utf8(&html)?;
    assert!(!html.contains(CLOSURE_SUDO));
    assert!(!html.contains(CANCEL));
    let before = browser.durable_state().await?;
    for (method, path, fields) in [
        ("GET", CLOSURE_SUDO, ""),
        ("POST", CLOSURE_SUDO, PASSWORD),
        ("POST", CANCEL, ""),
        ("POST", CANCEL, PASSWORD),
    ] {
        let response = browser.send(&rolled_back, method, path, fields).await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{method} {path}");
    }
    assert_eq!(browser.durable_state().await?, before);
    assert!(worker.has_pending(browser.owner).await?);

    let confirmed = browser
        .send(&paused_intake, "POST", CLOSURE_SUDO, PASSWORD)
        .await?;
    assert_eq!(confirmed.status(), StatusCode::FOUND);
    browser.adopt_rotation(&confirmed).await?;
    let response = browser
        .send(&paused_intake, "POST", CANCEL, PASSWORD)
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert!(!worker.has_pending(browser.owner).await?);
    let resolution: String =
        sqlx::query_scalar("SELECT resolution FROM plat3_closure_work WHERE termination_id=$1")
            .bind(termination)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(resolution, "CANCEL");
    db.close().await
}

async fn wait_for_account_lock(pool: &sqlx::PgPool, statement: &str) -> TestResult {
    use std::time::Duration;

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity
                 WHERE wait_event_type='Lock' AND cardinality(pg_blocking_pids(pid)) > 0
                   AND query LIKE $1)",
            )
            .bind(statement)
            .fetch_one(pool)
            .await?;
            if waiting {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn restoring_closure_does_not_offer_or_grant_sudo_for_new_intake() -> TestResult {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let browser = ClosureBrowser::new(&db.pool, "pl").await?;
    sqlx::query(
        "WITH cancelled AS (
             INSERT INTO account_terminations(account_id,scheduled_for,cancelled_at)
             VALUES($1,now()+interval '14 days',now()) RETURNING id
         )
         INSERT INTO plat3_closure_work(termination_id,account_id,generation,close_operation_id,resolution)
         SELECT id,$1,1,uuidv7(),'CANCEL' FROM cancelled",
    )
    .bind(browser.owner)
    .execute(&db.pool)
    .await?;
    let app = closure_app(&db.pool, true, true, false)?;
    let page = browser.send(&app, "GET", CLOSURE, "").await?;
    assert_eq!(page.status(), StatusCode::OK);
    let html = axum::body::to_bytes(page.into_body(), 65536).await?;
    let html = std::str::from_utf8(&html)?;
    assert!(html.contains("data-closure-game=\"restoration-pending\""));
    assert!(!html.contains(CLOSURE_SUDO));
    let before = browser.durable_state().await?;
    for (method, fields) in [("GET", ""), ("POST", ""), ("POST", PASSWORD)] {
        let response = browser.send(&app, method, CLOSURE_SUDO, fields).await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    assert_eq!(browser.durable_state().await?, before);
    db.close().await
}

#[tokio::test]
async fn cancellation_resolves_availability_before_form_refusal() -> TestResult {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let app = closure_app(&db.pool, false, false, false)?;
    for lang in ["pl", "en"] {
        let mut browser = ClosureBrowser::new(&db.pool, lang).await?;
        let before = browser.durable_state().await?;
        for fields in ["", PASSWORD] {
            let response = browser.send(&app, "POST", CANCEL, fields).await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{lang}");
        }
        assert_eq!(browser.durable_state().await?, before);
        let termination: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO account_terminations(account_id,created_at,scheduled_for)
             VALUES($1,now()-interval '15 days',now()-interval '1 day') RETURNING id",
        )
        .bind(browser.owner)
        .fetch_one(&db.pool)
        .await?;

        let malformed = browser.send(&app, "POST", CANCEL, "").await?;
        assert_eq!(malformed.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(browser.durable_state().await?, before);
        let missing_sudo = browser.send(&app, "POST", CANCEL, PASSWORD).await?;
        assert_eq!(missing_sudo.status(), StatusCode::FORBIDDEN);
        let confirmed = browser.send(&app, "POST", CLOSURE_SUDO, PASSWORD).await?;
        assert_eq!(confirmed.status(), StatusCode::FOUND);
        browser.adopt_rotation(&confirmed).await?;
        let cancelled = browser.send(&app, "POST", CANCEL, PASSWORD).await?;
        assert_eq!(cancelled.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            cancelled.headers()[header::LOCATION],
            format!("/{lang}/{CLOSURE}")
        );
        let events: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM account_termination_events e
             JOIN account_terminations t ON t.id=e.termination_id
             WHERE t.id=$1 AND t.cancelled_at IS NOT NULL AND e.kind='cancelled'",
        )
        .bind(termination)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(events, 1);
        let after = browser.durable_state().await?;
        for fields in ["", PASSWORD] {
            let replay = browser.send(&app, "POST", CANCEL, fields).await?;
            assert_eq!(replay.status(), StatusCode::NOT_FOUND);
        }
        assert_eq!(browser.durable_state().await?, after);
    }
    db.close().await
}

#[tokio::test]
async fn general_credentials_do_not_expose_disabled_closure_sudo() -> TestResult {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let mut browser = ClosureBrowser::new(&db.pool, "pl").await?;
    let app = closure_app(&db.pool, true, false, true)?;
    let before = browser.durable_state().await?;
    for (method, fields) in [("GET", ""), ("POST", ""), ("POST", PASSWORD)] {
        let response = browser.send(&app, method, CLOSURE_SUDO, fields).await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    assert_eq!(browser.durable_state().await?, before);

    let confirmed = browser.send(&app, "POST", "account/sudo", PASSWORD).await?;
    assert_eq!(confirmed.status(), StatusCode::FOUND);
    browser.adopt_rotation(&confirmed).await?;
    let after = browser.durable_state().await?;
    assert_eq!(after.confirmations, before.confirmations + 1);
    assert_ne!(after.sessions, before.sessions);
    db.close().await
}
