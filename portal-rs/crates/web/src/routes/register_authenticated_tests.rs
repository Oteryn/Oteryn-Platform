use super::*;
use crate::auth_test_database as database;
use axum::{body::Body, http::Request};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

#[tokio::test]
async fn authenticated_registration_redirects_without_creating_account()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let id: oteryn_identity::AccountId = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,locale) VALUES('existing@example.test','unused','en') RETURNING id").fetch_one(&db.pool).await?;
    let raw = "a".repeat(64);
    let csrf = "b".repeat(64);
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at) VALUES($1,$2,'registration-test',$3,now()+interval '1 hour',now()+interval '1 day')").bind(Sha256::digest(raw.as_bytes()).to_vec()).bind(id).bind(&csrf).execute(&db.pool).await?;
    let app = routes()
        .with_state(AppState {
            db: db.pool.clone(),
        })
        .layer(axum::middleware::from_fn_with_state(
            crate::session::SessionLayer::new(db.pool.clone()),
            crate::session::middleware,
        ))
        .layer(Extension(Language::En))
        .layer(Extension(crate::ratelimit::RateLimiter::new(
            db.pool.clone(),
        )))
        .layer(Extension(axum::extract::ConnectInfo(
            "192.0.2.82:1234".parse::<std::net::SocketAddr>()?,
        )));
    for (method, enabled) in [
        (axum::http::Method::GET, true),
        (axum::http::Method::POST, true),
        (axum::http::Method::GET, false),
        (axum::http::Method::POST, false),
    ] {
        let response = app
            .clone()
            .layer(Extension(AccountOverview(enabled)))
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri("/en/register")
                    .header("cookie", format!("{}={raw}", crate::session::COOKIE_NAME))
                    .header("x-csrf-token", &csrf)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers()["location"],
            if enabled { "/account" } else { "/en" }
        );
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM accounts")
            .fetch_one(&db.pool)
            .await?,
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM web_sessions WHERE account_id=$1")
            .bind(id)
            .fetch_one(&db.pool)
            .await?,
        1
    );
    db.close().await
}

#[tokio::test]
async fn expired_native_signup_redirects_only_signed_in_browsers()
-> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    sqlx::query("UPDATE registration_abuse_policy SET enabled=true")
        .execute(&db.pool)
        .await?;
    let account: sqlx::types::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES('stale-signup@example.test','unused','active','en',now()) RETURNING id",
    )
    .fetch_one(&db.pool)
    .await?;
    let raw = "a".repeat(64);
    let csrf = "b".repeat(64);
    let proof = "c".repeat(64);
    let selector = sqlx::types::Uuid::now_v7();
    let session_id: sqlx::types::Uuid = sqlx::query_scalar(
        "INSERT INTO web_sessions(id_hash,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,data)
         VALUES($1,$2,'registration-test',now()+interval '1 hour',now()+interval '1 day',
             jsonb_build_object('native_login_attempts',jsonb_build_array(
                 $3::jsonb || jsonb_build_object('proof_expires',now()-interval '1 second'))))
         RETURNING session_id",
    )
    .bind(Sha256::digest("d".repeat(64)).to_vec())
    .bind(&csrf)
    .bind(serde_json::json!({
        "id": selector, "target": "/oauth/authorize?state=expired",
        "proof": format!("{:x}", Sha256::digest(&proof)),
    }))
    .fetch_one(&db.pool)
    .await?;
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,authorization_generation,
             csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at)
         SELECT $1,id,native_security_generation,$2,'registration-test',
             now()+interval '1 hour',now()+interval '1 day'
         FROM accounts WHERE id=$3",
    )
    .bind(Sha256::digest(&raw).to_vec())
    .bind(&csrf)
    .bind(account)
    .execute(&db.pool)
    .await?;
    let app = crate::router(
        AppState {
            db: db.pool.clone(),
        },
        "../../static",
    )
    .layer(Extension(ConnectInfo(
        "192.0.2.82:1234".parse::<SocketAddr>()?,
    )));
    let continuation = format!("__Host-oteryn_native_{selector}={session_id}.{proof}");
    let signed_in = format!("{}={raw}; {continuation}", crate::session::COOKIE_NAME);
    for (locale, overview) in [("en", true), ("pl", false)] {
        let app = app.clone().layer(Extension(AccountOverview(overview)));
        let path = format!("/{locale}/register?native_login={selector}");
        let guest = app
            .clone()
            .oneshot(
                Request::get(&path)
                    .header("cookie", &continuation)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(guest.status(), StatusCode::BAD_REQUEST);
        let forbidden = app
            .clone()
            .oneshot(
                Request::post(&path)
                    .header("cookie", &signed_in)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
        for method in ["GET", "POST"] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(&path)
                        .header("cookie", &signed_in)
                        .header("x-csrf-token", &csrf)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            assert_eq!(
                response.headers()["location"],
                if overview { "/account" } else { "/pl" }
            );
            assert!(!response.headers().contains_key("set-cookie"));
        }
    }
    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM accounts), (SELECT count(*) FROM outbox),
                (SELECT count(*) FROM web_sessions WHERE id_hash=$1 AND account_id=$2)",
    )
    .bind(Sha256::digest(&raw).to_vec())
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(counts, (1, 0, 1));
    db.close().await
}

#[tokio::test]
async fn switching_account_with_previous_authorization_generation_is_refused()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let old: oteryn_identity::AccountId = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,locale) VALUES('old@example.test','unused','en') RETURNING id").fetch_one(&db.pool).await?;
    sqlx::query("UPDATE accounts SET email_verified_at=now() WHERE id=$1")
        .bind(old)
        .execute(&db.pool)
        .await?;
    let new: oteryn_identity::AccountId = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,locale) VALUES('new@example.test','unused','en') RETURNING id").fetch_one(&db.pool).await?;
    let hash = Sha256::digest("a".repeat(64).as_bytes()).to_vec();
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,authorization_generation,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at) SELECT $1,id,native_security_generation,'registration-test',$2,now()+interval '1 hour',now()+interval '1 day' FROM accounts WHERE id=$3").bind(&hash).bind("b".repeat(64)).bind(old).execute(&db.pool).await?;
    // This is the previous register -> rotate(Login(new)) UPDATE: it retains the
    // old account's login generation and the security trigger correctly rejects it.
    let error = sqlx::query("UPDATE web_sessions SET account_id=$2 WHERE id_hash=$1")
        .bind(&hash)
        .bind(new)
        .execute(&db.pool)
        .await
        .err()
        .ok_or("old authorization must not authenticate a different account")?;
    assert_eq!(
        error.as_database_error().and_then(|e| e.code()).as_deref(),
        Some("42501")
    );
    db.close().await
}

#[tokio::test]
async fn r7_registration_leaves_both_sessions_anonymous() -> Result<(), Box<dyn std::error::Error>>
{
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    sqlx::query("UPDATE registration_abuse_policy SET enabled=true")
        .execute(&db.pool)
        .await?;
    // Empty breach-cache range for the form password below.
    sqlx::query("INSERT INTO registration_password_ranges(prefix,suffixes,expires_at,complete,complete_xact) VALUES('AE9F0',ARRAY[]::text[],now()+interval '1 hour',true,pg_current_xact_id())").execute(&db.pool).await?;
    let app = routes()
        .with_state(AppState {
            db: db.pool.clone(),
        })
        .layer(axum::middleware::from_fn_with_state(
            crate::session::SessionLayer::new(db.pool.clone()),
            crate::session::middleware,
        ))
        .layer(Extension(Language::En))
        .layer(Extension(crate::ratelimit::RateLimiter::new(
            db.pool.clone(),
        )))
        .layer(Extension(axum::extract::ConnectInfo(
            "192.0.2.82:1234".parse::<std::net::SocketAddr>()?,
        )));
    let version = oteryn_identity::consents::DEFAULT_LEGAL_VERSION;
    oteryn_db::test_support::seed_final_signup_editions(&db.pool, version).await?;
    let first = sqlx::types::Uuid::now_v7();
    let second = sqlx::types::Uuid::now_v7();
    let first_target = "/oauth/authorize?response_type=code&state=first";
    let second_target = "/oauth/authorize?response_type=code&state=second";
    for (raw, selected, expected) in [
        ("a".repeat(64), first, true),
        ("c".repeat(64), second, false),
    ] {
        let csrf = "b".repeat(64);
        sqlx::query("INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at) VALUES($1,NULL,'registration-test',$2,now()+interval '1 hour',now()+interval '1 day')").bind(Sha256::digest(raw.as_bytes()).to_vec()).bind(&csrf).execute(&db.pool).await?;

        sqlx::query("UPDATE web_sessions SET data=$2 WHERE id_hash=$1")
            .bind(Sha256::digest(raw.as_bytes()).to_vec())
            .bind(serde_json::json!({"native_login_attempts": [
                {"id": second, "target": second_target}, {"id": first, "target": first_target},
            ]}))
            .execute(&db.pool)
            .await?;
        let path = format!("/en/register?native_login={selected}");
        let foreign = app
            .clone()
            .oneshot(Request::get(&path).body(Body::empty())?)
            .await?;
        assert_eq!(foreign.status(), StatusCode::BAD_REQUEST);
        let page = app
            .clone()
            .oneshot(
                Request::get(&path)
                    .header("cookie", format!("{}={raw}", crate::session::COOKIE_NAME))
                    .body(Body::empty())?,
            )
            .await?;
        let html = String::from_utf8(
            axum::body::to_bytes(page.into_body(), 100_000)
                .await?
                .to_vec(),
        )?;
        assert!(html.contains(&format!("action=\"{path}\"")));
        let response = app.clone().oneshot(Request::post(&path)
            .header("cookie", format!("{}={raw}", crate::session::COOKIE_NAME))
            .header("x-csrf-token", &csrf)
            .header("content-type","application/x-www-form-urlencoded")
            .body(Body::from(format!("email=new%40example.test&password=long-test-password99&password_confirmation=long-test-password99&terms={version}&privacy={version}")))?).await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let rotated = response.headers()["set-cookie"]
            .to_str()?
            .split(';')
            .next()
            .and_then(|cookie| cookie.split_once('='))
            .map(|(_, raw)| raw)
            .ok_or("rotated cookie")?;
        let saved: Option<String> = sqlx::query_scalar(
            "SELECT data->'native_signups'->0->>'target' FROM web_sessions WHERE id_hash=$1",
        )
        .bind(Sha256::digest(rotated.as_bytes()).to_vec())
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(saved.as_deref(), expected.then_some(first_target));
        let signed_in: i64 =
            sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id IS NOT NULL")
                .fetch_one(&db.pool)
                .await?;
        assert_eq!(signed_in, 0, "registration must leave an anonymous session");
    }
    db.close().await
}

#[tokio::test]
async fn signup_paused_page_links_to_localized_policies() -> Result<(), Box<dyn std::error::Error>>
{
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    sqlx::query("UPDATE registration_abuse_policy SET enabled=true")
        .execute(&db.pool)
        .await?;
    let app = crate::router(
        AppState {
            db: db.pool.clone(),
        },
        "../../static",
    );
    for (locale, message) in [
        ("en", "Registration is temporarily unavailable."),
        ("pl", "Rejestracja jest tymczasowo niedostępna."),
    ] {
        let response = app
            .clone()
            .oneshot(Request::get(format!("/{locale}/register")).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()["cache-control"], "no-store");
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024).await?;
        let body = std::str::from_utf8(&body)?;
        assert!(body.contains(message));
        for path in ["terms", "privacy"] {
            assert!(body.contains(&format!("href=\"/{locale}/legal/{path}\"")));
        }
        assert!(!body.contains("name=\"password\""));
        let json = app
            .clone()
            .oneshot(
                Request::get(format!("/{locale}/register"))
                    .header("accept", "application/json")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(json.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(json.headers()["content-type"], "application/json");
    }
    db.close().await
}
