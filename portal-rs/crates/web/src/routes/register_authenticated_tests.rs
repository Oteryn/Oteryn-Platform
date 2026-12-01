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
    let app = crate::router(
        AppState {
            db: db.pool.clone(),
        },
        "../../static",
    );
    let selector = sqlx::types::Uuid::now_v7();
    for lang in ["en", "pl"] {
        let response = app
            .clone()
            .oneshot(
                Request::get(format!("/{lang}/register?native_login={selector}"))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(response.into_body(), 100_000).await?;
        let html = std::str::from_utf8(&body)?;
        assert!(!html.contains("data-work-challenge"));
        assert!(!html.contains("name=\"password\""));
    }
    sqlx::query("UPDATE registration_abuse_policy SET enabled=true")
        .execute(&db.pool)
        .await?;
    // Empty breach-cache range for the form password below.
    sqlx::query("INSERT INTO registration_password_ranges(prefix,suffixes,expires_at,complete,complete_xact) VALUES('AE9F0',ARRAY[]::text[],now()+interval '1 hour',true,pg_current_xact_id())").execute(&db.pool).await?;
    let version = oteryn_identity::consents::DEFAULT_LEGAL_VERSION;
    oteryn_db::test_support::seed_final_signup_editions(&db.pool, version).await?;
    for (lang, address) in [("en", "192.0.2.82:1234"), ("pl", "192.0.2.83:1234")] {
        let app = app.clone().layer(Extension(axum::extract::ConnectInfo(
            address.parse::<std::net::SocketAddr>()?,
        )));
        native_signup(&db.pool, app, lang, version).await?;
    }
    db.close().await
}

async fn native_signup(
    pool: &sqlx::PgPool,
    app: Router,
    lang: &str,
    version: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let first = sqlx::types::Uuid::now_v7();
    let second = sqlx::types::Uuid::now_v7();
    let first_target = "/oauth/authorize?response_type=code&state=first";
    let second_target = "/oauth/authorize?response_type=code&state=second";
    let email = format!("new-{lang}@example.test");
    for (selected, other, expected) in [(first, second, true), (second, first, false)] {
        let raw = format!("{}{}", selected.simple(), other.simple());
        let csrf = raw.to_ascii_uppercase();
        sqlx::query("INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at,data) VALUES($1,NULL,'registration-test',$2,now()+interval '1 hour',now()+interval '1 day',$3)")
            .bind(Sha256::digest(raw.as_bytes()).to_vec())
            .bind(&csrf)
            .bind(serde_json::json!({"native_login_attempts": [
                {"id": second, "target": second_target}, {"id": first, "target": first_target},
            ]}))
            .execute(pool)
            .await?;
        let path = format!("/{lang}/register?native_login={selected}");
        let cookie = format!("{}={raw}", crate::session::COOKIE_NAME);
        let foreign = app
            .clone()
            .oneshot(Request::get(&path).body(Body::empty())?)
            .await?;
        assert_eq!(foreign.status(), StatusCode::BAD_REQUEST);
        let page = app
            .clone()
            .oneshot(
                Request::get(&path)
                    .header("cookie", &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(page.status(), StatusCode::OK);
        let html = String::from_utf8(
            axum::body::to_bytes(page.into_body(), 100_000)
                .await?
                .to_vec(),
        )?;
        let (challenge_path, _) = html
            .split_once(&format!("action=\"{path}\" data-work-challenge=\""))
            .and_then(|(_, rest)| rest.split_once('"'))
            .ok_or("native registration form must expose its work challenge")?;
        assert_eq!(challenge_path, format!("/{lang}/register/abuse/challenge"));
        assert!(html.contains("<script src=\"/register/abuse.js\" defer></script>"));
        assert!(html.contains(&format!("name=\"_csrf\" value=\"{csrf}\"")));

        let submit = |token, nonce| -> Result<_, Box<dyn std::error::Error>> {
            let fields = [
                ("email", email.as_str()),
                ("password", "long-test-password99"),
                ("password_confirmation", "long-test-password99"),
                ("terms", version),
                ("privacy", version),
                ("_csrf", csrf.as_str()),
                ("work_token", token),
                ("work_nonce", nonce),
            ];
            Ok(Request::post(&path)
                .header("cookie", &cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(serde_urlencoded::to_string(fields)?))?)
        };
        let refused = app.clone().oneshot(submit("", "")?).await?;
        assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert!(!refused.headers().contains_key("set-cookie"));
        let count = || {
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM accounts WHERE email=$1")
                .bind(&email)
                .fetch_one(pool)
        };
        assert_eq!(count().await?, if expected { 0 } else { 1 });

        let challenge = app
            .clone()
            .oneshot(
                Request::post(challenge_path)
                    .header("cookie", &cookie)
                    .header("x-csrf-token", &csrf)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(challenge.status(), StatusCode::OK);
        let challenge: serde_json::Value =
            serde_json::from_slice(&axum::body::to_bytes(challenge.into_body(), 4096).await?)?;
        assert_eq!(challenge["bits"], 16);
        let token = challenge["token"].as_str().ok_or("work challenge token")?;
        let nonce = (0..u64::MAX)
            .map(|nonce| nonce.to_string())
            .find(|nonce| oteryn_identity::abuse::valid_solution(token, nonce))
            .ok_or("work solution")?;
        let response = app.clone().oneshot(submit(token, &nonce)?).await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers()["location"],
            format!("/{lang}/register/check-inbox")
        );
        assert_eq!(count().await?, 1);
        let work_remaining: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM registration_work WHERE token_hash=$1)",
        )
        .bind(Sha256::digest(token.as_bytes()).to_vec())
        .fetch_one(pool)
        .await?;
        assert!(!work_remaining);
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
        .fetch_one(pool)
        .await?;
        assert_eq!(saved.as_deref(), expected.then_some(first_target));
        let signed_in: i64 =
            sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id IS NOT NULL")
                .fetch_one(pool)
                .await?;
        assert_eq!(signed_in, 0, "registration must leave an anonymous session");
    }
    Ok(())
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
