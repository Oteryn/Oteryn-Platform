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
        true,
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
    // Stamp the confirmation on the database clock after a delayed write.
    sqlx::raw_sql(
        "CREATE FUNCTION stamp_sudo_confirmation() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             PERFORM pg_sleep(0.02);
             NEW.created_at = clock_timestamp();
             RETURN NEW;
         END $$;
         CREATE TRIGGER stamp_sudo_confirmation BEFORE INSERT ON credential_security_events
         FOR EACH ROW WHEN (NEW.kind='sudo_confirmed') EXECUTE FUNCTION stamp_sudo_confirmation()",
    )
    .execute(&pool)
    .await?;
    let app = router(service.clone(), false, true);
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
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/en/account/sudo?return_to=export",
            &cookie,
            &csrf,
            "current_password=test+password",
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        response.headers()[header::LOCATION],
        "/en/account/privacy/export"
    );
    let rotated = response
        .headers()
        .get(header::SET_COOKIE)
        .ok_or("missing cookie")?
        .to_str()?
        .split(';')
        .next()
        .ok_or("missing cookie")?
        .to_owned();
    assert_ne!(rotated, cookie);
    assert_eq!(service.require_sudo(&hash).await?, None);
    let raw = rotated.split_once('=').ok_or("invalid cookie")?.1;
    let hash = Sha256::digest(raw.as_bytes()).to_vec();
    assert_eq!(service.require_sudo(&hash).await?, Some(id));
    let deadline_from_db: bool = sqlx::query_scalar(
        "SELECT s.sudo_until >= e.created_at + interval '15 minutes'
         FROM web_sessions s JOIN credential_security_events e USING(account_id)
         WHERE s.id_hash=$1 AND e.kind='sudo_confirmed'",
    )
    .bind(&hash)
    .fetch_one(&pool)
    .await?;
    assert!(deadline_from_db);
    let next_csrf: String =
        sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=$1")
            .bind(&hash)
            .fetch_one(&pool)
            .await?;
    assert_ne!(csrf, next_csrf);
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
    let success = router(service, false, true);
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
    let response = success.oneshot(request("POST","/en/password/change",&rotated,&next_csrf,"current_password=test+password&password=next+password&password_confirmation=next+password")?).await?;
    assert_eq!(response.status(), StatusCode::FOUND);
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
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id=$1")
        .bind(id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 0);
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
    let app = router(service, false, true);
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
    let app = router(service, false, true);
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
    let app = router(service, false, true).layer(Extension(limiter));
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
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let service = Credentials {
        pool: pool.clone(),
        enabled: false,
        revoker: Arc::new(credentials::TransactionalRevoker),
        notifications: Arc::new(
            oteryn_identity::sessions::security_notifications(pool.clone())
                .map_err(|error| error.to_string())?,
        ),
    };
    let path = "/en/account/sudo?return_to=closure";
    let csrf = "b".repeat(64);
    for intake in [true, false] {
        let id: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
             VALUES($1,$2,'active','en',now()) RETURNING id",
        )
        .bind(format!("closure-sudo-{intake}@example.test"))
        .bind(oteryn_identity::password::hash("test password")?)
        .fetch_one(pool)
        .await?;
        let raw = uuid::Uuid::now_v7().simple().to_string().repeat(2);
        let hash = Sha256::digest(raw.as_bytes()).to_vec();
        sqlx::query("INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at)
            VALUES($1,$2,$3,'closure sudo',now()+interval '1 hour',now()+interval '1 day')")
            .bind(&hash).bind(id).bind(&csrf).execute(pool).await?;
        let cookie = format!("{}={raw}", session::COOKIE_NAME);
        let app = router(service.clone(), intake, true);
        if !intake {
            let response = app
                .clone()
                .oneshot(request("GET", path, &cookie, &csrf, "")?)
                .await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            sqlx::query("INSERT INTO account_terminations(account_id,scheduled_for) VALUES($1,now()+interval '7 days')")
                .bind(id).execute(pool).await?;
        }
        for (method, path, proof, body, expected) in [
            ("GET", path, csrf.as_str(), "", StatusCode::OK),
            (
                "GET",
                "/en/password/change",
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
                path,
                "",
                "current_password=test+password",
                StatusCode::FORBIDDEN,
            ),
            (
                "POST",
                path,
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
        }
        let unconfirmed: bool =
            sqlx::query_scalar("SELECT sudo_until IS NULL FROM web_sessions WHERE id_hash=$1")
                .bind(&hash)
                .fetch_one(pool)
                .await?;
        assert!(unconfirmed);
        let response = app
            .oneshot(request(
                "POST",
                path,
                &cookie,
                &csrf,
                "current_password=test+password",
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(
            response.headers()[header::LOCATION],
            "/en/account/privacy/delete"
        );
        let confirmed: bool = sqlx::query_scalar("SELECT sudo_until>clock_timestamp() AND id_hash<>$2 FROM web_sessions WHERE account_id=$1")
            .bind(id).bind(&hash).fetch_one(pool).await?;
        assert!(confirmed);
    }
    db.close().await
}

#[tokio::test]
async fn postgres_credentials_destinations_follow_login_availability()
-> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    let pool = &db.pool;
    cache_range(pool, "next password", false).await?;
    let original = oteryn_identity::password::hash("test password")?;
    let service = Credentials {
        pool: pool.clone(),
        enabled: true,
        revoker: Arc::new(credentials::TransactionalRevoker),
        notifications: Arc::new(
            oteryn_identity::sessions::security_notifications(pool.clone())
                .map_err(|error| error.to_string())?,
        ),
    };
    for (index, (lang, changed, unavailable)) in [
        (
            "en",
            "Your password has been changed",
            "Password sign-in is currently unavailable",
        ),
        (
            "pl",
            "Twoje hasło zostało zmienione",
            "Logowanie hasłem jest obecnie niedostępne",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let app = router(service.clone(), false, false);
        let path = format!("/{lang}/password/change");
        for path in [path.clone(), format!("/{lang}/account/sudo")] {
            let response = app
                .clone()
                .oneshot(request("GET", &path, "", "", "")?)
                .await?;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert!(!response.headers().contains_key(header::LOCATION));
            let html = String::from_utf8(
                axum::body::to_bytes(response.into_body(), 200_000)
                    .await?
                    .to_vec(),
            )?;
            assert!(html.contains(unavailable));
            assert!(!html.contains(&format!("href=\"/{lang}/login\"")));

            let response = router(service.clone(), false, true)
                .oneshot(request("GET", &path, "", "", "")?)
                .await?;
            assert_eq!(response.status(), StatusCode::FOUND);
            assert_eq!(response.headers()[header::LOCATION], "/login");
        }
        let id: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
             VALUES($1,$2,'active',$3,now()) RETURNING id",
        )
        .bind(format!("credentials-{lang}@example.test"))
        .bind(&original)
        .bind(lang)
        .fetch_one(pool)
        .await?;
        let raw = format!("{:064x}", index + 1);
        let hash = Sha256::digest(raw.as_bytes()).to_vec();
        let csrf = "b".repeat(64);
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at)
             VALUES($1,$2,$3,'test',now()+interval '1 hour',now()+interval '1 day')",
        ).bind(&hash).bind(id).bind(&csrf).execute(pool).await?;
        let cookie = format!("{}={raw}", session::COOKIE_NAME);
        let valid = "current_password=test+password&password=next+password&password_confirmation=next+password";
        let response = app
            .clone()
            .oneshot(request("POST", &path, &cookie, "wrong", valid)?)
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let stored: String = sqlx::query_scalar("SELECT password_hash FROM accounts WHERE id=$1")
            .bind(id)
            .fetch_one(pool)
            .await?;
        assert_eq!(stored, original);

        let response = app
            .clone()
            .oneshot(request("POST", &path, &cookie, &csrf, valid)?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!response.headers().contains_key(header::LOCATION));
        assert!(
            response.headers()[header::SET_COOKIE]
                .to_str()?
                .contains("Max-Age=0")
        );
        let html = String::from_utf8(
            axum::body::to_bytes(response.into_body(), 65536)
                .await?
                .to_vec(),
        )?;
        assert!(html.contains(changed));
        assert!(html.contains(unavailable));
        let stored: String = sqlx::query_scalar("SELECT password_hash FROM accounts WHERE id=$1")
            .bind(id)
            .fetch_one(pool)
            .await?;
        assert!(oteryn_identity::password::verify("next password", &stored));
        let sessions: i64 =
            sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id=$1")
                .bind(id)
                .fetch_one(pool)
                .await?;
        assert_eq!(sessions, 0);
        let replay = app
            .oneshot(request("POST", &path, &cookie, &csrf, valid)?)
            .await?;
        assert_eq!(replay.status(), StatusCode::FORBIDDEN);
    }
    db.close().await
}
