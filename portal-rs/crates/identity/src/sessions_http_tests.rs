#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[path = "sessions_test_db.rs"]
mod database;
use super::*;
use axum::routing::get;
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use tower::ServiceExt;
type TestResult = Result<(), Box<dyn std::error::Error>>;
fn request(method: &str, path: &str, cookie: &str, body: &str) -> Request<Body> {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body.to_owned()))
        .unwrap();
    req.extensions_mut()
        .insert(ConnectInfo("192.0.2.8:1234".parse::<SocketAddr>().unwrap()));
    req
}
async fn fixture(pool: &PgPool, agent: &str) -> (uuid::Uuid, String, String, uuid::Uuid) {
    let account = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,email_verified_at,locale) VALUES($1,'unused','active',now(),'en') RETURNING id").bind(format!("{}@example.invalid",uuid::Uuid::now_v7())).fetch_one(pool).await.unwrap();
    let raw = "a".repeat(64);
    let csrf = "b".repeat(64);
    let id = sqlx::query_scalar("INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at,authorization_generation) SELECT $1,id,$3,$4,now()+interval '1 hour',now()+interval '2 hours',native_security_generation FROM accounts WHERE id=$2 RETURNING session_id")
        .bind(Sha256::digest(raw.as_bytes()).to_vec()).bind(account).bind(agent).bind(&csrf).fetch_one(pool).await.unwrap();
    (account, format!("{}={raw}", session::COOKIE_NAME), csrf, id)
}
#[tokio::test]
async fn postgres_session_page_csrf_owner_bad_input_and_signout() -> TestResult {
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let (account, cookie, csrf, id) = fixture(&db.pool, "<script>alert(1)</script>").await;
    let app =
        router(db.pool.clone(), SessionLayer::new(db.pool.clone())).layer(Extension(Language::En));
    let response = app
        .clone()
        .oneshot(request("GET", "/en/account/sessions", &cookie, ""))
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
    assert!(html.contains("This session"));
    assert!(html.contains("&"));
    assert!(!html.contains("<script>"));
    let localized = app
        .clone()
        .oneshot(request("GET", "/pl/account/sessions", &cookie, ""))
        .await?;
    assert_eq!(localized.headers()[header::CONTENT_LANGUAGE], "pl");
    let localized = String::from_utf8(to_bytes(localized.into_body(), 100_000).await?.to_vec())?;
    assert!(localized.contains("Ta sesja"));
    assert!(html.contains("name=\"_csrf\""));
    assert_eq!(
        app.clone()
            .oneshot(request("POST", "/en/account/sessions/all", &cookie, ""))
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        app.clone()
            .oneshot(request(
                "POST",
                "/en/account/sessions/invalid",
                &cookie,
                &format!("_csrf={csrf}")
            ))
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    let foreign = uuid::Uuid::now_v7();
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/en/account/sessions/{foreign}"),
            &cookie,
            &format!("_csrf={csrf}"),
        ))
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    let response = app
        .clone()
        .oneshot(request(
            "DELETE",
            "/en/account/sessions",
            &cookie,
            &format!("_csrf={csrf}"),
        ))
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/en/account/sessions");
    assert_eq!(
        app.clone()
            .oneshot(request("GET", "/en/account/sessions", &cookie, ""))
            .await?
            .status(),
        StatusCode::OK,
    );
    let response = app
        .clone()
        .oneshot(request(
            "DELETE",
            &format!("/en/account/sessions/{foreign}"),
            &cookie,
            &format!("_csrf={csrf}"),
        ))
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/en/account/sessions");
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/en/account/sessions/{id}"),
            &cookie,
            &format!("_csrf={csrf}"),
        ))
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(response.headers()[header::LOCATION], "/en/login");
    assert!(!response.headers().contains_key(header::SET_COOKIE));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id=$1")
        .bind(account)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 0);
    assert_eq!(
        app.clone()
            .oneshot(request("GET", "/en/account/sessions", &cookie, ""))
            .await?
            .status(),
        StatusCode::FOUND
    );
    db.close().await?;
    Ok(())
}
#[test]
fn cookie_validation_denies_ambiguous_and_malformed_input() {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::COOKIE,
        format!("{}={}", session::COOKIE_NAME, "a".repeat(64))
            .parse()
            .unwrap(),
    );
    assert!(cookie_hash(&headers).is_some());
    headers.append(
        header::COOKIE,
        format!("{}={}", session::COOKIE_NAME, "b".repeat(64))
            .parse()
            .unwrap(),
    );
    assert!(cookie_hash(&headers).is_none());
    assert!(!valid_cookie("bad"));
    assert!(!valid_cookie(&"X".repeat(64)));
}

#[tokio::test]
async fn postgres_session_panel_displays_suspension_onset_in_english_and_polish() -> TestResult {
    use oteryn_identity::security_revocations::{Page, read_page};

    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL is required")?;
    let (account, cookie, _, _) = fixture(&db.pool, "Sessions reader").await;
    // Retained evidence for an elapsed suspension whose first export was delayed.
    sqlx::query(
        "INSERT INTO identity_effective_suspensions(sanction_id, account_id, effective_at)
                 VALUES (uuidv7(), $1, '2025-04-15 12:34:56+00')",
    )
    .bind(account)
    .execute(&db.pool)
    .await?;
    read_page(
        &db.pool,
        Page {
            after: None,
            limit: 1,
        },
    )
    .await?;
    let app =
        router(db.pool.clone(), SessionLayer::new(db.pool.clone())).layer(Extension(Language::En));
    for (lang, label) in [
        ("en", "Account restriction took effect"),
        ("pl", "Ograniczenie konta weszło w życie"),
    ] {
        let path = format!("/{lang}/account/sessions");
        let response = app
            .clone()
            .oneshot(request("GET", &path, &cookie, ""))
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_LANGUAGE], lang);
        let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
        assert!(html.contains(&format!("{label} · 2025-04-15 12:34:56 UTC")));
        assert_eq!(
            app.clone()
                .oneshot(request("GET", &path, "", ""))
                .await?
                .status(),
            StatusCode::FOUND
        );
    }
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn postgres_login_observer_commits_before_cookie_and_denies_enqueue_failure() -> TestResult {
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let (account, cookie, _, _) = fixture(&db.pool, "Observer browser").await;
    // Exercise the exact public rotation API used by T04, behind its session middleware.
    async fn sign_in(
        Extension(session): Extension<BrowserSession>,
        Extension(account): Extension<uuid::Uuid>,
    ) -> Result<Response, StatusCode> {
        session::rotate(&session, session::PrivilegeChange::Login(account))
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        Ok(redirect("/en/"))
    }
    let app = Router::new()
        .route("/en/login", get(|| async { StatusCode::OK }).post(sign_in))
        .route_layer(axum::middleware::from_fn_with_state(
            SessionLayer::new(db.pool.clone()),
            session::middleware,
        ))
        .layer(Extension(account))
        .layer(axum::middleware::from_fn_with_state(
            db.pool.clone(),
            observe_login,
        ));
    let token: String =
        sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE account_id=$1")
            .bind(account)
            .fetch_one(&db.pool)
            .await?;
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/en/login",
            &cookie,
            &format!("_csrf={token}"),
        ))
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    let rotated = response.headers()[header::SET_COOKIE]
        .to_str()?
        .split(';')
        .next()
        .ok_or("missing cookie")?
        .to_owned();
    assert!(rotated.starts_with(session::COOKIE_NAME));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM email_outbox")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 1);
    // A malformed mailbox is a notification refusal; no authenticated cookie escapes.
    sqlx::query("UPDATE accounts SET email='invalid mailbox' WHERE id=$1")
        .bind(account)
        .execute(&db.pool)
        .await?;
    // The mailbox change revokes the account's sessions (credential-change trigger), so a
    // fresh browser session for the same account observes the refusal.
    let raw = "c".repeat(64);
    let token = "d".repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at) VALUES($1,$2,'Changed browser',$3,now()+interval '1 hour',now()+interval '2 hours')")
        .bind(Sha256::digest(raw.as_bytes()).to_vec())
        .bind(account)
        .bind(&token)
        .execute(&db.pool)
        .await?;
    let new_cookie = format!("{}={raw}", session::COOKIE_NAME);
    let response = app
        .oneshot(request(
            "POST",
            "/en/login",
            &new_cookie,
            &format!("_csrf={token}"),
        ))
        .await?;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(response.headers().get(header::SET_COOKIE).is_none());
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id=$1")
        .bind(account)
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 0);
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn audit02_shared_login_completion_deduplicates_history_and_email() -> TestResult {
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let (account, cookie, _, _) = fixture(&db.pool, "Audit completion browser").await;
    let app =
        Router::new()
            .route(
                "/complete",
                get(
                    move |State(pool): State<PgPool>,
                          Extension(session): Extension<BrowserSession>| async move {
                        for _ in 0..2 {
                            let hash = session
                                .identity_hash()
                                .await
                                .ok_or(StatusCode::UNAUTHORIZED)?;
                            Sessions { pool: pool.clone() }
                                .record_login(&Actor { account, hash })
                                .await
                                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
                        }
                        Ok::<_, StatusCode>(StatusCode::OK)
                    },
                ),
            )
            .route_layer(axum::middleware::from_fn_with_state(
                SessionLayer::new(db.pool.clone()),
                session::middleware,
            ))
            .with_state(db.pool.clone());
    assert_eq!(
        app.oneshot(request("GET", "/complete", &cookie, ""))
            .await?
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM security_events WHERE account_id=$1 AND kind='login_succeeded'"
        )
        .bind(account)
        .fetch_one(&db.pool)
        .await?,
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM email_outbox WHERE account_id=$1 AND category='security'"
        )
        .bind(account)
        .fetch_one(&db.pool)
        .await?,
        1
    );
    db.close().await
}

#[tokio::test]
async fn session_revocation_notice_is_consumed_once() -> TestResult {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let (_, cookie, csrf, _) = fixture(&db.pool, "browser").await;
    let app =
        router(db.pool.clone(), SessionLayer::new(db.pool.clone())).layer(Extension(Language::En));
    let path = "/en/account/sessions";
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            &format!("{path}/{}", uuid::Uuid::now_v7()),
            &cookie,
            &format!("_csrf={csrf}"),
        ))
        .await?;
    assert_eq!(response.headers()[header::LOCATION], path);
    for expect_notice in [true, false] {
        let page = app
            .clone()
            .oneshot(request("GET", path, &cookie, ""))
            .await?;
        assert_eq!(page.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(page.into_body(), 100_000).await?.to_vec())?;
        assert_eq!(html.contains("role=\"status\""), expect_notice);
    }
    db.close().await
}

#[tokio::test]
async fn delete_session_redirect_requires_get() -> TestResult {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let (account, cookie, csrf, _) = fixture(&db.pool, "browser").await;
    let other: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at)
         VALUES(sha256('other'::bytea),$1,'other',$2,now()+interval '1 hour',now()+interval '2 hours') RETURNING session_id",
    ).bind(account).bind(&csrf).fetch_one(&db.pool).await?;
    let app =
        router(db.pool.clone(), SessionLayer::new(db.pool.clone())).layer(Extension(Language::En));
    let path = "/en/account/sessions";
    let target = format!("{path}/{other}");
    for (target, form, expected) in [
        (target.as_str(), String::new(), StatusCode::FORBIDDEN),
        (
            "/en/account/sessions/bad",
            format!("_csrf={csrf}"),
            StatusCode::BAD_REQUEST,
        ),
        (
            target.as_str(),
            format!("_csrf={csrf}"),
            StatusCode::SEE_OTHER,
        ),
        (path, format!("_csrf={csrf}"), StatusCode::SEE_OTHER),
    ] {
        let response = app
            .clone()
            .oneshot(request("DELETE", target, &cookie, &form))
            .await?;
        assert_eq!(response.status(), expected);
        if expected == StatusCode::SEE_OTHER {
            assert_eq!(response.headers()[header::LOCATION], path);
            assert_eq!(
                app.clone()
                    .oneshot(request("GET", path, &cookie, ""))
                    .await?
                    .status(),
                StatusCode::OK
            );
        }
    }
    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id=$1")
            .bind(account)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(remaining, 1);
    db.close().await
}

#[tokio::test]
async fn postgres_session_routes_return_home_when_login_disabled() -> TestResult {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let layer = SessionLayer::new(db.pool.clone());
    let app = router_with_login(db.pool.clone(), layer, false);
    let response = app
        .clone()
        .oneshot(request("GET", "/pl/account/sessions", "", ""))
        .await?;
    assert_eq!(response.headers()[header::LOCATION], "/pl/");
    let (_, cookie, csrf, _) = fixture(&db.pool, "browser").await;
    let refused = app
        .clone()
        .oneshot(request(
            "POST",
            "/en/account/sessions/all",
            &cookie,
            "_csrf=bad",
        ))
        .await?;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let signed_out = app
        .oneshot(request(
            "POST",
            "/en/account/sessions/all",
            &cookie,
            &format!("_csrf={csrf}"),
        ))
        .await?;
    assert_eq!(signed_out.status(), StatusCode::FOUND);
    assert_eq!(signed_out.headers()[header::LOCATION], "/en/");
    assert!(
        signed_out.headers()[header::SET_COOKIE]
            .to_str()?
            .contains("Max-Age=0")
    );
    db.close().await
}

#[tokio::test]
async fn postgres_refused_password_completion_withholds_cookie_until_a_new_sign_in() -> TestResult {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    sqlx::query("INSERT INTO accounts(email,password_hash,status,email_verified_at,locale) VALUES('completion@example.test',$1,'active',now(),'en')")
        .bind(oteryn_identity::password::hash("test password")?)
        .execute(&db.pool).await?;
    let app = crate::login_http::test_login_router(db.pool.clone());
    let page = app
        .clone()
        .oneshot(request("GET", "/en/login", "", ""))
        .await?;
    let guest = page.headers()[header::SET_COOKIE]
        .to_str()?
        .split(';')
        .next()
        .ok_or("guest")?
        .to_owned();
    let csrf: String = sqlx::query_scalar("SELECT csrf_token FROM web_sessions")
        .fetch_one(&db.pool)
        .await?;
    sqlx::query(
        "ALTER TABLE security_events ADD CONSTRAINT fail_login CHECK (kind <> 'login_succeeded')",
    )
    .execute(&db.pool)
    .await?;
    let form =
        |csrf: &str| format!("_csrf={csrf}&email=completion%40example.test&password=test+password");
    assert_eq!(
        app.clone()
            .oneshot(request("POST", "/en/login", &guest, &form("bad")))
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    let refused = app
        .clone()
        .oneshot(request("POST", "/en/login", &guest, &form(&csrf)))
        .await?;
    assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(!refused.headers().contains_key(header::SET_COOKIE));
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM web_sessions WHERE account_id IS NOT NULL"
        )
        .fetch_one(&db.pool)
        .await?,
        0,
        "a refused sign-in record must leave no signed-in session"
    );
    sqlx::query("ALTER TABLE security_events DROP CONSTRAINT fail_login")
        .execute(&db.pool)
        .await?;
    let page = app
        .clone()
        .oneshot(request("GET", "/en/login", "", ""))
        .await?;
    let guest = page.headers()[header::SET_COOKIE]
        .to_str()?
        .split(';')
        .next()
        .ok_or("guest")?;
    let token = guest.split_once('=').ok_or("guest")?.1;
    let csrf: String =
        sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=sha256($1::bytea)")
            .bind(token.as_bytes())
            .fetch_one(&db.pool)
            .await?;
    let signed_in = app
        .oneshot(request("POST", "/en/login", guest, &form(&csrf)))
        .await?;
    assert_eq!(signed_in.status(), StatusCode::FOUND);
    assert!(signed_in.headers().contains_key(header::SET_COOKIE));
    db.close().await
}

#[tokio::test]
async fn failed_login_observer_revokes_session_after_waiting_for_ingress() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let (account, cookie, _, _) = fixture(&db.pool, "Observer browser").await;
    // Leave a valid persisted session, then force its audit to fail.
    sqlx::query(
        "ALTER TABLE security_events ADD CONSTRAINT refuse_login_event
         CHECK (kind <> 'login_succeeded') NOT VALID",
    )
    .execute(&db.pool)
    .await?;
    let hash: Vec<u8> = sqlx::query_scalar("SELECT id_hash FROM web_sessions WHERE account_id=$1")
        .bind(account)
        .fetch_one(&db.pool)
        .await?;
    let cookie = axum::http::HeaderValue::from_str(&cookie)?;
    let app = Router::new()
        .route(
            "/en/login",
            axum::routing::post(move || async move {
                let mut response = redirect("/en/");
                response.headers_mut().insert(header::SET_COOKIE, cookie);
                response
            }),
        )
        .layer(axum::middleware::from_fn_with_state(
            db.pool.clone(),
            observe_login,
        ));
    let response = oteryn_db::test_support::contend_authority_writer(
        &db.pool,
        &hash,
        app.oneshot(Request::post("/en/login").body(Body::empty())?),
    )
    .await??;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(response.headers().get(header::SET_COOKIE).is_none());
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT FROM web_sessions WHERE id_hash=$1)")
            .bind(hash)
            .fetch_one(&db.pool)
            .await?;
    assert!(!exists);
    db.close().await
}

#[tokio::test]
async fn postgres_login_observer_survives_a_closed_connection() -> TestResult {
    use oteryn_db::test_support::{
        ConnectionLoss, connections_lost, lose_connections, untested_pool,
    };
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let (account, cookie, csrf, _) = fixture(&db.pool, "Observer browser").await;
    let pool = untested_pool(&db.pool).await?;
    let sign_in = move |Extension(session): Extension<BrowserSession>| async move {
        session::rotate(&session, session::PrivilegeChange::Login(account))
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        Ok::<_, StatusCode>(redirect("/en/"))
    };
    let app = Router::new()
        .route("/en/login", get(|| async { StatusCode::OK }).post(sign_in))
        .route_layer(axum::middleware::from_fn_with_state(
            SessionLayer::new(pool.clone()),
            session::middleware,
        ))
        .layer(axum::middleware::from_fn_with_state(
            pool.clone(),
            observe_login,
        ));
    lose_connections(
        &pool,
        ConnectionLoss::Waiting,
        1,
        "AFTER UPDATE ON web_sessions FOR EACH ROW WHEN (NEW.id_hash<>OLD.id_hash)",
    )
    .await?;
    let response = app
        .oneshot(request(
            "POST",
            "/en/login",
            &cookie,
            &format!("_csrf={csrf}"),
        ))
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert!(response.headers().contains_key(header::SET_COOKIE));
    assert!(connections_lost(&pool, 1).await?);
    let recorded: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM security_events WHERE account_id=$1 AND kind='login_succeeded'",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(recorded, 1);
    pool.close().await;
    db.close().await
}

#[test]
fn devices_lists_only_enabled_sections_in_both_languages() -> TestResult {
    for pl in [true, false] {
        for sessions in [false, true] {
            for browsers in [false, true] {
                for game in [false, true] {
                    let page = Devices {
                        lang: if pl { "pl" } else { "en" },
                        pl,
                        sessions: sessions.then(Vec::new),
                        browsers: browsers.then(Vec::new),
                        game: game.then(Vec::new),
                    }
                    .render()?;
                    assert_eq!(page.contains("/account/sessions"), sessions);
                    assert_eq!(page.contains("/mfa#remembered-devices"), browsers);
                    assert_eq!(page.contains("/account/security/native-devices"), game);
                    assert!(page.contains(if pl {
                        "Twoje urządzenia"
                    } else {
                        "Your devices"
                    }));
                }
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn postgres_devices_shows_owner_sessions_and_requires_sign_in() -> TestResult {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let (_, cookie, _, _) = fixture(&db.pool, "Owner browser").await;
    sqlx::query("WITH other AS (
        INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
        VALUES('other@example.invalid','unused','active',now(),'en') RETURNING id,native_security_generation
    ) INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at,authorization_generation)
      SELECT sha256('other'::bytea),id,'Other browser',repeat('c',64),now()+interval '1 hour',now()+interval '2 hours',native_security_generation FROM other")
        .execute(&db.pool).await?;
    let app = devices_router(
        db.pool.clone(),
        SessionLayer::new(db.pool.clone()),
        (true, true, true),
    );
    for lang in ["pl", "en"] {
        let path = &format!("/{lang}/account/devices");
        let response = app
            .clone()
            .oneshot(request("GET", path, &cookie, ""))
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
        assert!(html.contains("Owner browser"));
        assert!(!html.contains("Other browser"));
        assert!(!html.contains("/mfa#remembered-devices"));
        assert!(html.contains(&format!("/{lang}/account/security/native-devices")));
    }
    let response = app
        .oneshot(request("GET", "/account/devices", "invalid", ""))
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    db.close().await
}
