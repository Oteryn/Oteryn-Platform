#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;
use axum::{
    body::{Body, to_bytes},
    http::Request,
    routing::get,
};
use tower::ServiceExt;
#[path = "passkeys_test_db.rs"]
mod database;
const CSRF: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const COOKIE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
async fn seed_session(db: &database::Database, account: Option<Uuid>) {
    // Safe synthetic browser material, never a real credential.
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at,authorization_generation)
         VALUES (sha256($1::bytea),$2,'test',$3,now()+interval '1 hour',now()+interval '1 day',
                 (SELECT native_security_generation FROM accounts WHERE id=$2))",
    )
        .bind(COOKIE.as_bytes()).bind(account).bind(CSRF).execute(&db.pool).await.unwrap();
}
async fn app(db: &database::Database, account: Option<Uuid>) -> Router {
    seed_session(db, account).await;
    test_router(db)
}
fn test_router(db: &database::Database) -> Router {
    let service = Passkeys::new(db.pool.clone(), "example.test", "https://example.test").unwrap();
    let mut sessions = SessionLayer::new(db.pool.clone());
    sessions.csrf.trusted_origins = vec!["https://example.test".into()];
    router(service, sessions)
}
fn request(path: &str, body: &str, csrf: &str, peer: bool) -> Request<Body> {
    let mut request = Request::builder()
        .method("POST")
        .uri(format!("/en/account/passkeys/{path}"))
        .header("content-type", "application/json")
        .header("cookie", format!("{}={COOKIE}", session::COOKIE_NAME))
        .header("origin", "https://example.test")
        .header("x-csrf-token", csrf)
        .body(Body::from(body.to_owned()))
        .unwrap();
    if peer {
        request
            .extensions_mut()
            .insert(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>().unwrap()));
    }
    request
}
#[tokio::test]
async fn postgres_passkey_media_refusal_creates_no_anonymous_session() {
    let Some(db) = database::Database::open().await.unwrap() else {
        return;
    };
    let app = oteryn_web::secure_public(app(&db, None).await);
    let agent = "passkey-media-negotiation-test";
    for (accept, status, sessions) in [
        ("application/json", StatusCode::NOT_ACCEPTABLE, 0),
        ("text/html", StatusCode::OK, 1),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::get("/en/account/passkeys")
                    .header("accept", accept)
                    .header("user-agent", agent)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        assert_eq!(
            response.headers().get_all("set-cookie").iter().count(),
            sessions
        );
        let rows: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM web_sessions WHERE user_agent_summary=$1 AND account_id IS NULL",
        )
        .bind(agent)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(rows, sessions as i64);
    }
    db.close().await.unwrap();
}

#[tokio::test]
async fn postgres_browser_csrf_peer_input_and_limiter_refusals() {
    let Some(db) = database::Database::open().await.unwrap() else {
        return;
    };
    let app = app(&db, None).await;
    for _ in 0..4 {
        let response = app
            .clone()
            .oneshot(request("authenticate/start", "{}", "", true))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action='passkey.http_refused'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(count, 0, "anonymous passkeys audit rows");
    assert_eq!(
        app.clone()
            .oneshot(request("authenticate/start", "{}", "wrong", true))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        app.clone()
            .oneshot(request("authenticate/start", "{}", CSRF, false))
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        app.clone()
            .oneshot(request("register/start", "{", CSRF, true))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        app.clone()
            .oneshot(request(
                "register/start",
                r#"{"password":"wrong"}"#,
                CSRF,
                true
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        app.clone()
            .oneshot(request(
                "authenticate/start",
                r#"{"unexpected":1}"#,
                CSRF,
                true
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let response = app
        .clone()
        .oneshot(request("authenticate/start", "{}", CSRF, true))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let body = to_bytes(response.into_body(), 65536).await.unwrap();
    let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(
        value["options"]["publicKey"]["allowCredentials"]
            .as_array()
            .is_none_or(|v| v.is_empty())
    );
    assert!(value.get("state").is_none());
    oteryn_db::test_support::wait_for_rate_window(
        &db.pool,
        oteryn_web::ratelimit::NamedPolicy::IdentityLoginSource.window_seconds(),
        30,
    )
    .await
    .unwrap();
    let mut limited = false;
    for _ in 0..21 {
        if app
            .clone()
            .oneshot(request("authenticate/start", "{}", CSRF, true))
            .await
            .unwrap()
            .status()
            == StatusCode::TOO_MANY_REQUESTS
        {
            limited = true;
            break;
        }
    }
    assert!(limited);
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action='passkey.http_refused'")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(count, 0);
    db.close().await.unwrap();
}
#[tokio::test]
async fn postgres_password_confirmation_and_localized_page() {
    let Some(db) = database::Database::open().await.unwrap() else {
        return;
    };
    let hash = oteryn_identity::password::hash("test-only-password").unwrap();
    let account: Uuid = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,email_verified_at,locale) VALUES ('test@example.test',$1,'active',now(),'en') RETURNING id").bind(hash).fetch_one(&db.pool).await.unwrap();
    let app = app(&db, Some(account)).await;
    for path in [
        "register/start",
        "00000000-0000-0000-0000-000000000000/remove",
        "bad/remove",
    ] {
        assert_eq!(
            app.clone()
                .oneshot(request(path, r#"{"password":"wrong"}"#, CSRF, true))
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
    }
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action='passkey.refused' AND actor=$1",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(count, 3);
    let response = app
        .clone()
        .oneshot(request(
            "register/start",
            r#"{"password":"test-only-password"}"#,
            CSRF,
            true,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        app.clone()
            .oneshot(request("authenticate/start", "{}", CSRF, true))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let response = app
        .oneshot(
            Request::builder()
                .uri("/pl/account/passkeys")
                .header("cookie", format!("{}={COOKIE}", session::COOKIE_NAME))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = String::from_utf8(
        to_bytes(response.into_body(), 65536)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(body.contains("Klucze dostępu"));
    assert!(body.contains("/static/passkeys.js"));
    db.close().await.unwrap();
}

#[tokio::test]
async fn postgres_passkey_navigation_matches_route_eligibility() {
    let Some(db) = database::Database::open().await.unwrap() else {
        return;
    };
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
         VALUES ('navigation@example.test','unused','active',now(),'en') RETURNING id",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let mut registry = oteryn_ui::Registry::default();
    registry.account = true;
    registry.section(
        true,
        "account-passkeys",
        "shell-account-passkeys",
        "account/passkeys",
        oteryn_ui::Group::Account,
        false,
    );
    let app = test_router(&db)
        .route(
            "/en/",
            get(
                |Extension(chrome): Extension<oteryn_ui::Chrome>| async move {
                    oteryn_ui::home(&chrome, &oteryn_ui::HomeData::default())
                },
            ),
        )
        .layer(axum::middleware::from_fn_with_state(
            oteryn_web::chrome::Shell {
                registry,
                sessions: SessionLayer::new(db.pool.clone()),
            },
            oteryn_web::chrome::middleware,
        ));
    let route = "/en/account/passkeys";
    let request = |uri| {
        Request::get(uri)
            .header("cookie", format!("{}={COOKIE}", session::COOKIE_NAME))
            .body(Body::empty())
            .unwrap()
    };
    for (status, verified, mfa_required, expected) in [
        ("active", true, false, StatusCode::OK),
        ("active", true, true, StatusCode::FORBIDDEN),
        ("active", false, false, StatusCode::FORBIDDEN),
        ("suspended", true, false, StatusCode::FORBIDDEN),
    ] {
        sqlx::query(
            "UPDATE accounts SET status=$2,
             email_verified_at=CASE WHEN $3 THEN now() ELSE NULL END,
             login_mfa_required=$4 WHERE id=$1",
        )
        .bind(account)
        .bind(status)
        .bind(verified)
        .bind(mfa_required)
        .execute(&db.pool)
        .await
        .unwrap();
        // Account state transitions can revoke sessions. Give each fixture a valid session.
        seed_session(&db, Some(account)).await;
        let passkeys = app.clone().oneshot(request(route)).await.unwrap();
        assert_eq!(
            passkeys.status(),
            expected,
            "{status}, {verified}, {mfa_required}"
        );
        let home = app.clone().oneshot(request("/en/")).await.unwrap();
        assert_eq!(home.status(), StatusCode::OK);
        let html = to_bytes(home.into_body(), 1024 * 1024).await.unwrap();
        let html = std::str::from_utf8(&html).unwrap();
        assert!(html.contains("data-account-link"), "valid signed-in shell");
        assert_eq!(
            html.contains("href=\"/en/account/passkeys\""),
            expected == StatusCode::OK,
            "{status}, {verified}, {mfa_required}",
        );
        sqlx::query("DELETE FROM web_sessions WHERE id_hash=sha256($1::bytea)")
            .bind(COOKIE.as_bytes())
            .execute(&db.pool)
            .await
            .unwrap();
    }
    db.close().await.unwrap();
}

async fn finish_browser_login(
    db: &database::Database,
    native_checkout: Option<&str>,
    report: Option<&str>,
) -> (Uuid, serde_json::Value, String) {
    finish_browser_login_within(db, native_checkout, report, None).await
}

/// `lifetime` ends the anonymous session's idle and absolute deadlines that
/// soon, shorter than a full ceremony.
async fn finish_browser_login_within(
    db: &database::Database,
    native_checkout: Option<&str>,
    report: Option<&str>,
    lifetime: Option<&str>,
) -> (Uuid, serde_json::Value, String) {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as b64};
    use serde_json::json;
    use sha2::{Digest, Sha256};

    let account: Uuid = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,email_verified_at,locale) VALUES ('passkey@example.test','unused','active',now(),'en') RETURNING id")
        .fetch_one(&db.pool).await.unwrap();
    let pair = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let public = pair.public_key_raw();
    let signing = rustls::crypto::aws_lc_rs::sign::any_supported_type(
        &rustls::pki_types::PrivatePkcs8KeyDer::from(pair.serialize_der()).into(),
    )
    .unwrap()
    .choose_scheme(&[rustls::SignatureScheme::ECDSA_NISTP256_SHA256])
    .unwrap();
    let id = account.as_bytes();
    let registered = json!({"cred": {
        "cred_id": b64.encode(id), "cred": {"type_":"ES256","key":{"EC_EC2":{
            "curve":"SECP256R1","x":b64.encode(&public[1..33]),"y":b64.encode(&public[33..])}}},
        "counter":0,"user_verified":true,"backup_eligible":false,"backup_state":false,
        "registration_policy":"required","extensions":{},"attestation":{"data":"None","metadata":"None"},
        "attestation_format":"none"
    }});
    sqlx::query(
        "INSERT INTO account_passkeys(account_id,credential_id,credential) VALUES ($1,$2,$3)",
    )
    .bind(account)
    .bind(id.as_slice())
    .bind(registered)
    .execute(&db.pool)
    .await
    .unwrap();
    let mut app = app(db, None).await;
    if report.is_some() {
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
        app = app.layer(axum::middleware::from_fn_with_state(
            oteryn_web::chrome::Shell {
                registry,
                sessions: SessionLayer::new(db.pool.clone()),
            },
            oteryn_web::chrome::middleware,
        ));
    }
    let attempt = Uuid::now_v7();
    let data = json!({
        "oauth_return": native_checkout.unwrap_or(RETURN_TARGET),
        "mfa_pending": "previous challenge",
        "mfa_grant": "previous grant",
        "native_login_attempts": [{"id":attempt,"target":RETURN_TARGET}],
    });
    sqlx::query("UPDATE web_sessions SET data=$1")
        .bind(data)
        .execute(&db.pool)
        .await
        .unwrap();
    let mut absolute = None;
    if let Some(lifetime) = lifetime {
        absolute = Some(
            sqlx::query_scalar::<_, sqlx::types::time::OffsetDateTime>(
                "UPDATE web_sessions SET idle_expires_at=clock_timestamp()+$1::interval,
                    absolute_expires_at=clock_timestamp()+$1::interval
                 RETURNING absolute_expires_at",
            )
            .bind(lifetime)
            .fetch_one(&db.pool)
            .await
            .unwrap(),
        );
    }
    let start = app
        .clone()
        .oneshot(request("authenticate/start", "{}", CSRF, true))
        .await
        .unwrap();
    assert_eq!(start.status(), StatusCode::OK);
    let start: serde_json::Value =
        serde_json::from_slice(&to_bytes(start.into_body(), 65536).await.unwrap()).unwrap();
    if let Some(absolute) = absolute {
        // The pending sign-in keeps its binding: same CSRF token, same
        // deadline, and a ceremony that ends with the session.
        assert!(start.get("csrf").is_none());
        let (kept, within): (sqlx::types::time::OffsetDateTime, bool) = sqlx::query_as(
            "SELECT s.absolute_expires_at, c.expires_at<=least(s.idle_expires_at,s.absolute_expires_at)
             FROM passkey_ceremonies c JOIN web_sessions s ON c.session_hash=sha256(s.csrf_token::bytea)
             WHERE c.purpose='authenticate' AND s.csrf_token=$1",
        )
        .bind(CSRF)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(kept, absolute);
        assert!(within);
    }
    let client = json!({"type":"webauthn.get","origin":"https://example.test",
        "challenge":start["options"]["publicKey"]["challenge"]})
    .to_string();
    let mut data = Sha256::digest(b"example.test").to_vec();
    data.extend([5, 0, 0, 0, 1]); // User present and verified, signature counter 1.
    let mut signed = data.clone();
    signed.extend(Sha256::digest(client.as_bytes()));
    let finish = json!({"token":start["token"],"credential":{
        "type":"public-key","id":b64.encode(id),"rawId":b64.encode(id),"extensions":{},
        "response":{"userHandle":b64.encode(id),"authenticatorData":b64.encode(data),
        "clientDataJSON":b64.encode(client),"signature":b64.encode(signing.sign(&signed).unwrap())}
    }});
    let finish = finish.to_string();
    if native_checkout.is_some() {
        let bad = app
            .clone()
            .oneshot(request(
                &format!("authenticate/finish?native_login={}", Uuid::now_v7()),
                &finish,
                CSRF,
                true,
            ))
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::FORBIDDEN);
    }
    let uri = if native_checkout.is_some() {
        format!("authenticate/finish?native_login={attempt}")
    } else if let Some(report) = report {
        let query = serde_urlencoded::to_string([("report", report)]).unwrap();
        let page = app
            .clone()
            .oneshot(
                Request::get(format!("/en/account/passkeys?{query}"))
                    .header(header::COOKIE, format!("{}={COOKIE}", session::COOKIE_NAME))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(page.status(), StatusCode::OK);
        let html = crate::login_http::tests::body(page).await.unwrap();
        let selector = crate::login_http::tests::attribute(&html, "data-login-query=\"").unwrap();
        assert!(selector.starts_with("?report="));
        format!("authenticate/finish{selector}")
    } else {
        "authenticate/finish".into()
    };
    let response = app
        .oneshot(request(&uri, &finish, CSRF, true))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find(|value| value.starts_with(session::COOKIE_NAME) && !value.contains("Max-Age=0"))
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    (
        account,
        serde_json::from_slice(&to_bytes(response.into_body(), 65536).await.unwrap()).unwrap(),
        cookie,
    )
}

#[tokio::test]
async fn postgres_passkey_login_returns_to_selected_report() {
    let db = database::Database::open()
        .await
        .unwrap()
        .expect("PostgreSQL required");
    let report = "/en/account/journal/reports?week=1794787200&format=csv&dataset=drops";
    let (account, result, _) = finish_browser_login(&db, None, Some(report)).await;
    assert_eq!(result["location"], report);
    let actor: Uuid =
        sqlx::query_scalar("SELECT account_id FROM web_sessions WHERE account_id IS NOT NULL")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(actor, account);
    db.close().await.unwrap();
}

const RETURN_TARGET: &str = "/oauth/authorize?response_type=code&client_id=c&state=s";

#[tokio::test]
async fn passkey_login_discards_pending_mfa_and_grant() {
    let db = database::Database::open()
        .await
        .unwrap()
        .expect("PostgreSQL required");
    let (account, _, _) = finish_browser_login(&db, None, None).await;
    let data: serde_json::Value =
        sqlx::query_scalar("SELECT data FROM web_sessions WHERE account_id=$1")
            .bind(account)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    for key in ["mfa_pending", "mfa_grant"] {
        assert!(
            data[key].as_str().unwrap_or_default().is_empty(),
            "{key} survived login"
        );
    }
    db.close().await.unwrap();
}

#[tokio::test]
async fn passkey_login_consumes_oauth_return() {
    let db = database::Database::open()
        .await
        .unwrap()
        .expect("PostgreSQL required");
    let (account, result, _) = finish_browser_login(&db, None, None).await;
    assert_eq!(result["location"], RETURN_TARGET);
    let stored: Option<String> =
        sqlx::query_scalar("SELECT data->>'oauth_return' FROM web_sessions WHERE account_id=$1")
            .bind(account)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(stored, None);
    db.close().await.unwrap();
}

#[tokio::test]
async fn native_passkey_login_preserves_checkout_return() {
    let db = database::Database::open()
        .await
        .unwrap()
        .expect("PostgreSQL required");
    let checkout = oteryn_payments::coin::checkout_path(Uuid::now_v7());
    let (account, result, _) = finish_browser_login(&db, Some(&checkout), None).await;
    assert_eq!(result["location"], RETURN_TARGET);
    let stored: String =
        sqlx::query_scalar("SELECT data->>'oauth_return' FROM web_sessions WHERE account_id=$1")
            .bind(account)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(stored, checkout);
    db.close().await.unwrap();
}

#[tokio::test]
async fn passkey_login_near_the_absolute_deadline_keeps_its_continuation() {
    // Ordinary sign-in with a stored return, then a native sign-in.
    for native in [false, true] {
        let db = database::Database::open()
            .await
            .unwrap()
            .expect("PostgreSQL required");
        let checkout = oteryn_payments::coin::checkout_path(Uuid::now_v7());
        let (account, result, _) = finish_browser_login_within(
            &db,
            native.then_some(checkout.as_str()),
            None,
            Some("2 minutes"),
        )
        .await;
        assert_eq!(result["location"], RETURN_TARGET, "native: {native}");
        let stored: Option<String> = sqlx::query_scalar(
            "SELECT data->>'oauth_return' FROM web_sessions WHERE account_id=$1",
        )
        .bind(account)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(stored, native.then_some(checkout), "native: {native}");
        db.close().await.unwrap();
    }
}

#[tokio::test]
async fn passkey_management_distinguishes_storage_failure_from_refusal()
-> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
         VALUES('list@example.test','unused','active',now(),'en') RETURNING id",
    )
    .fetch_one(&db.pool)
    .await?;
    let app = app(&db, Some(id)).await;
    let page = || {
        Request::get("/en/account/passkeys")
            .header("cookie", format!("{}={COOKIE}", session::COOKIE_NAME))
            .body(Body::empty())
    };
    assert_eq!(app.clone().oneshot(page()?).await?.status(), StatusCode::OK);
    sqlx::query("UPDATE accounts SET status='suspended' WHERE id=$1")
        .bind(id)
        .execute(&db.pool)
        .await?;
    seed_session(&db, Some(id)).await;
    assert_eq!(
        app.clone().oneshot(page()?).await?.status(),
        StatusCode::FORBIDDEN
    );
    sqlx::query("UPDATE accounts SET status='active' WHERE id=$1")
        .bind(id)
        .execute(&db.pool)
        .await?;
    seed_session(&db, Some(id)).await;
    sqlx::query("ALTER TABLE account_passkeys RENAME TO unavailable_passkeys")
        .execute(&db.pool)
        .await?;
    assert_eq!(
        app.oneshot(page()?).await?.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    db.close().await
}

#[tokio::test]
async fn passkey_management_accepts_a_legacy_password_without_revoking_its_session()
-> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let hash = oteryn_identity::password::PasswordConfig {
        memory_kib: 8192,
        ..Default::default()
    }
    .hash("test-only-password")?;
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
         VALUES ('legacy@example.test',$1,'active',now(),'en') RETURNING id",
    )
    .bind(&hash)
    .fetch_one(&db.pool)
    .await?;
    let app = app(&db, Some(account)).await;
    let proof = r#"{"password":"test-only-password"}"#;
    assert_eq!(
        app.clone()
            .oneshot(request(
                "register/start",
                r#"{"password":"wrong"}"#,
                CSRF,
                true
            ))
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        app.clone()
            .oneshot(request("register/start", proof, CSRF, true))
            .await?
            .status(),
        StatusCode::OK
    );
    let credential: Uuid = sqlx::query_scalar(
        "INSERT INTO account_passkeys(account_id,credential_id,credential)
         VALUES ($1,decode('01','hex'),'{}') RETURNING id",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(
        app.oneshot(request(&format!("{credential}/remove"), proof, CSRF, true))
            .await?
            .status(),
        StatusCode::OK
    );
    let (stored, has_key, has_session): (String, bool, bool) = sqlx::query_as(
        "SELECT password_hash,EXISTS(SELECT 1 FROM account_passkeys WHERE account_id=a.id),
                EXISTS(SELECT 1 FROM web_sessions WHERE account_id=a.id)
         FROM accounts a WHERE id=$1",
    )
    .bind(account)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(stored, hash);
    assert!(!has_key);
    assert!(!has_session);
    db.close().await
}

#[tokio::test]
async fn postgres_legacy_password_preserves_passkey_registration_and_removal_binding()
-> Result<(), Box<dyn std::error::Error>> {
    use oteryn_identity::password::{PasswordConfig, needs_rehash};

    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let password = "legacy test password";
    let legacy = PasswordConfig {
        memory_kib: 4096,
        ..PasswordConfig::default()
    }
    .hash(password)?;
    assert!(needs_rehash(&legacy));
    let owner: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
         VALUES('legacy@example.test',$1,'active',now(),'en') RETURNING id",
    )
    .bind(&legacy)
    .fetch_one(&db.pool)
    .await?;
    let app = app(&db, Some(owner)).await;
    let start = "register/start";
    let proof = serde_json::json!({"password":password}).to_string();
    for (body, csrf) in [(r#"{"password":"wrong"}"#, CSRF), (proof.as_str(), "wrong")] {
        assert_eq!(
            app.clone()
                .oneshot(request(start, body, csrf, true))
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
    }
    let response = app
        .clone()
        .oneshot(request(start, &proof, CSRF, true))
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let (hash, ceremony, live): (String, bool, bool) = sqlx::query_as(
        "SELECT password_hash, EXISTS(SELECT FROM passkey_ceremonies WHERE account_id=$1),
                EXISTS(SELECT FROM web_sessions WHERE account_id=$1)
         FROM accounts WHERE id=$1",
    )
    .bind(owner)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(hash, legacy);
    assert!(ceremony && live);

    let (key, other): (Uuid, Uuid) = sqlx::query_as(
        "WITH other_account AS (
             INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
             VALUES('other@example.test','unused','active',now(),'pl') RETURNING id
         ), owner_key AS (
             INSERT INTO account_passkeys(account_id,credential_id,credential)
             VALUES ($1,decode('01','hex'),'{}') RETURNING id
         ), other_key AS (
             INSERT INTO account_passkeys(account_id,credential_id,credential)
             SELECT id,decode('02','hex'),'{}' FROM other_account RETURNING id
         )
         SELECT owner_key.id,other_key.id FROM owner_key,other_key",
    )
    .bind(owner)
    .fetch_one(&db.pool)
    .await?;
    let own_path = format!("{key}/remove");
    let other_path = format!("{other}/remove");
    for (path, body) in [
        (&own_path, r#"{"password":"wrong"}"#),
        (&other_path, proof.as_str()),
    ] {
        assert_eq!(
            app.clone()
                .oneshot(request(path, body, CSRF, true))
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
    }
    let mut removal = request(&own_path, "", CSRF, true);
    *removal.uri_mut() = format!("/pl/account/passkeys/{own_path}").parse()?;
    removal.headers_mut().insert(
        header::CONTENT_TYPE,
        "application/x-www-form-urlencoded".parse()?,
    );
    *removal.body_mut() = Body::from(format!("_csrf={CSRF}&password=legacy+test+password"));
    let response = app.oneshot(removal).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let expected = if std::env::var("OTERYN_ACCOUNT_LOGIN").as_deref() == Ok("true") {
        "/pl/login"
    } else {
        "/pl/account/passkeys"
    };
    assert_eq!(response.headers()[header::LOCATION], expected);
    let (hash, own_exists, other_exists, live): (String, bool, bool, bool) = sqlx::query_as(
        "SELECT password_hash, EXISTS(SELECT FROM account_passkeys WHERE id=$2),
                EXISTS(SELECT FROM account_passkeys WHERE id=$3),
                EXISTS(SELECT FROM web_sessions WHERE account_id=$1)
         FROM accounts WHERE id=$1",
    )
    .bind(owner)
    .bind(key)
    .bind(other)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(hash, legacy);
    assert!(!own_exists && other_exists && !live);
    db.close().await?;
    Ok(())
}

#[tokio::test]
async fn postgres_passkey_session_can_sign_out_with_password_login_off()
-> Result<(), Box<dyn std::error::Error>> {
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let (account, _, cookie) = finish_browser_login(&db, None, None).await;
    let app = crate::login_http::router(db.pool.clone(), false, SessionLayer::new(db.pool.clone()));
    for (lang, account_menu) in [("en", false), ("pl", true)] {
        let mut registry = oteryn_ui::Registry::default();
        registry.account = account_menu;
        let shell = Router::new()
            .route(
                &format!("/{lang}/"),
                get(
                    |Extension(chrome): Extension<oteryn_ui::Chrome>| async move {
                        oteryn_ui::home(&chrome, &oteryn_ui::HomeData::default())
                    },
                ),
            )
            .layer(axum::middleware::from_fn_with_state(
                oteryn_web::chrome::Shell {
                    registry,
                    sessions: SessionLayer::new(db.pool.clone()),
                },
                oteryn_web::chrome::middleware,
            ));
        for signed_in in [false, true] {
            let req = Request::get(format!("/{lang}/"))
                .header(header::COOKIE, if signed_in { cookie.as_str() } else { "" })
                .body(Body::empty())?;
            let response = shell.clone().oneshot(req).await?;
            let html = to_bytes(response.into_body(), 1024 * 1024).await?;
            assert_eq!(
                std::str::from_utf8(&html)?.contains(&format!("action=\"/{lang}/logout\"")),
                signed_in
            );
        }
    }
    let csrf: String =
        sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE account_id=$1")
            .bind(account)
            .fetch_one(&db.pool)
            .await?;
    let post = |lang: &str, csrf: &str| {
        Request::post(format!("/{lang}/logout"))
            .header(header::COOKIE, &cookie)
            .header("x-csrf-token", csrf)
            .body(Body::empty())
    };
    for lang in ["en", "pl"] {
        assert_eq!(
            app.clone()
                .oneshot(Request::get(format!("/{lang}/login")).body(Body::empty())?)
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            app.clone().oneshot(post(lang, "bad")?).await?.status(),
            StatusCode::FORBIDDEN
        );
    }
    let response = app.clone().oneshot(post("pl", &csrf)?).await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(response.headers()[header::LOCATION], "/pl/");
    let live: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT FROM web_sessions WHERE account_id=$1)")
            .bind(account)
            .fetch_one(&db.pool)
            .await?;
    assert!(!live);
    assert_eq!(
        app.oneshot(post("en", &csrf)?).await?.status(),
        StatusCode::FORBIDDEN
    );
    db.close().await?;
    Ok(())
}

async fn browser_assertion(
    db: &database::Database,
    lang: &str,
) -> (Uuid, Router, serde_json::Value) {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as b64};
    use serde_json::json;
    use sha2::{Digest, Sha256};

    let account: Uuid = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,email_verified_at,locale) VALUES ('passkey@example.test','unused','active',now(),'en') RETURNING id")
        .fetch_one(&db.pool).await.unwrap();
    let pair = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let public = pair.public_key_raw();
    let signing = rustls::crypto::aws_lc_rs::sign::any_supported_type(
        &rustls::pki_types::PrivatePkcs8KeyDer::from(pair.serialize_der()).into(),
    )
    .unwrap()
    .choose_scheme(&[rustls::SignatureScheme::ECDSA_NISTP256_SHA256])
    .unwrap();
    let id = account.as_bytes();
    let registered = json!({"cred": {
        "cred_id": b64.encode(id), "cred": {"type_":"ES256","key":{"EC_EC2":{
            "curve":"SECP256R1","x":b64.encode(&public[1..33]),"y":b64.encode(&public[33..])}}},
        "counter":0,"user_verified":true,"backup_eligible":false,"backup_state":false,
        "registration_policy":"required","extensions":{},"attestation":{"data":"None","metadata":"None"},
        "attestation_format":"none"
    }});
    sqlx::query(
        "INSERT INTO account_passkeys(account_id,credential_id,credential) VALUES ($1,$2,$3)",
    )
    .bind(account)
    .bind(id.as_slice())
    .bind(registered)
    .execute(&db.pool)
    .await
    .unwrap();
    let app = app(db, None).await;
    sqlx::query("UPDATE web_sessions SET data=jsonb_build_object('oauth_return',$1::text,'mfa_pending','previous challenge','mfa_grant','previous grant')")
        .bind(RETURN_TARGET).execute(&db.pool).await.unwrap();
    let mut start = request("authenticate/start", "{}", CSRF, true);
    *start.uri_mut() = format!("/{lang}/account/passkeys/authenticate/start")
        .parse()
        .unwrap();
    let start = app.clone().oneshot(start).await.unwrap();
    assert_eq!(start.status(), StatusCode::OK);
    let start: serde_json::Value =
        serde_json::from_slice(&to_bytes(start.into_body(), 65536).await.unwrap()).unwrap();
    let client = json!({"type":"webauthn.get","origin":"https://example.test",
        "challenge":start["options"]["publicKey"]["challenge"]})
    .to_string();
    let mut data = Sha256::digest(b"example.test").to_vec();
    data.extend([5, 0, 0, 0, 1]); // User present and verified, signature counter 1.
    let mut signed = data.clone();
    signed.extend(Sha256::digest(client.as_bytes()));
    let finish = json!({"token":start["token"],"credential":{
        "type":"public-key","id":b64.encode(id),"rawId":b64.encode(id),"extensions":{},
        "response":{"userHandle":b64.encode(id),"authenticatorData":b64.encode(data),
        "clientDataJSON":b64.encode(client),"signature":b64.encode(signing.sign(&signed).unwrap())}
    }});
    (account, app, finish)
}

#[tokio::test]
async fn passkey_finish_survives_concurrent_email_verification() {
    use sha2::{Digest, Sha256};
    use std::time::Duration;

    const CHILD: &str = "OTERYN_TEST_PASSKEY_VERIFICATION_RACE";
    if std::env::var_os(CHILD).is_none() {
        assert!(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "passkeys_http::tests::passkey_finish_survives_concurrent_email_verification"
                ])
                .env(CHILD, "1")
                .env("OTERYN_ACCOUNT_PASSKEYS", "true")
                .env("OTERYN_PUBLIC_ORIGIN", "https://example.test")
                .env("OTERYN_WEBAUTHN_RP_ID", "example.test")
                .status()
                .unwrap()
                .success()
        );
        return;
    }
    for lang in ["pl", "en"] {
        let db = database::Database::open()
            .await
            .unwrap()
            .expect("PostgreSQL required");
        let (account, _, assertion) = browser_assertion(&db, lang).await;
        let finish_request = || {
            let mut request = request("authenticate/finish", &assertion.to_string(), CSRF, true);
            *request.uri_mut() = format!("/{lang}/account/passkeys/authenticate/finish")
                .parse()
                .unwrap();
            request
        };
        // Verification needs the pending account's password with the link.
        let password = "verification race password";
        let pending: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,locale)
             VALUES('verify-passkey@example.test',$2,$1) RETURNING id",
        )
        .bind(lang)
        .bind(oteryn_identity::password::hash(password).unwrap())
        .fetch_one(&db.pool)
        .await
        .unwrap();
        let verification_token = "c".repeat(64);
        sqlx::query(
            "INSERT INTO account_email_tokens(account_id,token_hash,purpose,expires_at)
             VALUES($1,$2,'verify_email',now()+interval '1 hour')",
        )
        .bind(pending)
        .bind(Sha256::digest(verification_token.as_bytes()).to_vec())
        .execute(&db.pool)
        .await
        .unwrap();

        let mut blocker = db.pool.begin().await.unwrap();
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *blocker)
            .await
            .unwrap();
        // Hold the ceremony row: the finish request has resolved its guest
        // session and waits before it takes the delivery authority prefix,
        // which verification also needs.
        sqlx::query(
            "SELECT 1 FROM passkey_ceremonies p JOIN accounts a ON a.id=$1
             WHERE p.purpose='authenticate' FOR UPDATE OF p",
        )
        .bind(account)
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
        // Rebuild the passkey router after start. Finish must use the stored ceremony.
        let app = configured_router(db.pool.clone()).unwrap();
        let finishing = tokio::spawn(app.clone().oneshot(finish_request()));
        tokio::time::timeout(Duration::from_secs(2), async {
            while !sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)))",
            )
            .bind(pid)
            .fetch_one(&db.pool)
            .await
            .unwrap()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let verification = oteryn_web::router(
            oteryn_web::AppState {
                db: db.pool.clone(),
            },
            "static",
        );
        let form = serde_urlencoded::to_string([("_csrf", CSRF), ("password", password)]).unwrap();
        let mut verify = request("", &form, CSRF, true);
        *verify.uri_mut() = format!("/{lang}/verify-email?token={verification_token}")
            .parse()
            .unwrap();
        verify.headers_mut().remove(header::ORIGIN);
        verify.headers_mut().insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/x-www-form-urlencoded"),
        );
        let verified = verification.oneshot(verify).await.unwrap();
        blocker.rollback().await.unwrap();
        assert_eq!(verified.status(), StatusCode::OK);

        let response = finishing.await.unwrap().unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = response.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap();
        let token = cookie
            .strip_prefix(&format!("{}=", session::COOKIE_NAME))
            .unwrap();
        assert_ne!(token, COOKIE);
        let (csrf, data): (String, serde_json::Value) = sqlx::query_as(
            "SELECT csrf_token,data FROM web_sessions
             WHERE id_hash=$1 AND account_id=$2 AND authorization_generation=
                (SELECT native_security_generation FROM accounts WHERE id=$2)",
        )
        .bind(Sha256::digest(token.as_bytes()).to_vec())
        .bind(account)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_ne!(csrf, CSRF);
        assert_eq!(data, serde_json::json!({}));
        let page = app
            .clone()
            .oneshot(
                Request::get(format!("/{lang}/account/passkeys"))
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(page.status(), StatusCode::OK);
        let page = to_bytes(page.into_body(), 65536).await.unwrap();
        assert!(std::str::from_utf8(&page).unwrap().contains("/remove"));
        assert!(
            !sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM web_sessions WHERE id_hash=$1)"
            )
            .bind(Sha256::digest(COOKIE.as_bytes()).to_vec())
            .fetch_one(&db.pool)
            .await
            .unwrap()
        );
        assert_eq!(
            app.oneshot(finish_request()).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
        let (counter, ceremonies, audits, events): (i32, i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT (credential #>> '{cred,counter}')::int FROM account_passkeys WHERE account_id=$1),
                    (SELECT count(*) FROM passkey_ceremonies),
                    (SELECT count(*) FROM audit_log WHERE actor=$1 AND action='passkey.authenticated'),
                    (SELECT count(*) FROM security_events WHERE account_id=$1 AND kind='login_succeeded')",
        )
        .bind(account)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!((counter, ceremonies, audits, events), (1, 0, 1, 1));
        db.close().await.unwrap();
    }
}

#[tokio::test]
async fn passkey_finish_burns_invalid_assertion() {
    let db = database::Database::open()
        .await
        .unwrap()
        .expect("PostgreSQL required");
    let (account, app, assertion) = browser_assertion(&db, "en").await;
    let state = || async {
        sqlx::query_as::<_, (i32, i64, i64)>(
            "SELECT (SELECT (credential #>> '{cred,counter}')::int FROM account_passkeys WHERE account_id=$1),
                    (SELECT count(*) FROM passkey_ceremonies),
                    (SELECT count(*) FROM web_sessions WHERE account_id=$1)",
        )
        .bind(account)
        .fetch_one(&db.pool)
        .await
        .unwrap()
    };
    let finish = |assertion: &serde_json::Value| {
        app.clone().oneshot(request(
            "authenticate/finish",
            &assertion.to_string(),
            CSRF,
            true,
        ))
    };
    let mut invalid = assertion.clone();
    invalid["credential"]["response"]["signature"] = "AA".into();
    let refused = finish(&invalid).await.unwrap();
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    assert!(!refused.headers().contains_key(header::SET_COOKIE));
    assert_eq!(state().await, (0, 0, 0));
    assert_eq!(
        finish(&assertion).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );

    db.close().await.unwrap();
}

#[tokio::test]
async fn passkey_finish_retries_after_login_recording_failure() {
    let db = database::Database::open()
        .await
        .unwrap()
        .expect("PostgreSQL required");
    let (account, app, assertion) = browser_assertion(&db, "en").await;
    sqlx::query(
        "ALTER TABLE security_events ADD CONSTRAINT deny_login_recording CHECK (kind <> 'login_succeeded')",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let finish = || request("authenticate/finish", &assertion.to_string(), CSRF, true);
    let failed = app.clone().oneshot(finish()).await.unwrap();
    assert_eq!(failed.status(), StatusCode::FORBIDDEN);
    assert!(!failed.headers().contains_key(header::SET_COOKIE));
    let state = || async {
        sqlx::query_as::<_, (i32, i64, i64, i64)>(
            "SELECT (SELECT (credential #>> '{cred,counter}')::int FROM account_passkeys WHERE account_id=$1),
                    (SELECT count(*) FROM passkey_ceremonies),
                    (SELECT count(*) FROM web_sessions WHERE account_id=$1),
                    (SELECT count(*) FROM audit_log WHERE actor=$1 AND action='passkey.authenticated')",
        )
        .bind(account)
        .fetch_one(&db.pool)
        .await
        .unwrap()
    };
    assert_eq!(state().await, (0, 1, 0, 0));
    sqlx::query("ALTER TABLE security_events DROP CONSTRAINT deny_login_recording")
        .execute(&db.pool)
        .await
        .unwrap();
    let retried = app.oneshot(finish()).await.unwrap();
    assert_eq!(retried.status(), StatusCode::OK);
    assert!(retried.headers().contains_key(header::SET_COOKIE));
    assert_eq!(state().await, (1, 0, 1, 1));
    db.close().await.unwrap();
}

#[tokio::test]
async fn passkey_flag_off_hides_links_and_refuses_routes() {
    const CHILD: &str = "OTERYN_TEST_PASSKEY_FLAG_OFF";
    if std::env::var_os(CHILD).is_none() {
        assert!(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "passkeys_http::tests::passkey_flag_off_hides_links_and_refuses_routes"
                ])
                .env(CHILD, "1")
                .env("OTERYN_ACCOUNT_LOGIN", "true")
                .env("OTERYN_ACCOUNT_PASSKEYS", "false")
                .env("OTERYN_PUBLIC_ORIGIN", "https://example.test")
                .status()
                .unwrap()
                .success()
        );
        return;
    }
    let db = database::Database::open()
        .await
        .unwrap()
        .expect("PostgreSQL required");
    let app = configured_router(db.pool.clone())
        .unwrap()
        .merge(crate::login_http::configured_router(db.pool.clone()));
    for lang in ["pl", "en"] {
        let login = app
            .clone()
            .oneshot(
                Request::get(format!("https://example.test/{lang}/login"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(login.status(), StatusCode::OK);
        let body = to_bytes(login.into_body(), 1024 * 1024).await.unwrap();
        let body = std::str::from_utf8(&body).unwrap();
        assert!(body.contains("name=\"password\""));
        assert!(!body.contains("/account/passkeys"));
        let mut finish = request("authenticate/finish", "{}", CSRF, true);
        *finish.uri_mut() = format!("/{lang}/account/passkeys/authenticate/finish")
            .parse()
            .unwrap();
        assert_eq!(
            app.clone().oneshot(finish).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
    }
    db.close().await.unwrap();
}

#[test]
fn passkey_changes_return_to_an_available_destination() {
    assert_eq!(sign_in_path("pl", true), "/pl/login");
    assert_eq!(sign_in_path("en", true), "/en/login");
    // Without password sign-in there is no login page; stay on passkeys.
    assert_eq!(sign_in_path("pl", false), "/pl/account/passkeys");
    assert_eq!(sign_in_path("en", false), "/en/account/passkeys");
}

#[tokio::test]
async fn postgres_passkey_login_renews_expiring_anonymous_binding() {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as b64};
    use serde_json::json;
    use sha2::{Digest, Sha256};

    for lang in ["en", "pl"] {
        let db = database::Database::open()
            .await
            .unwrap()
            .expect("PostgreSQL required");
        let account: Uuid = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,email_verified_at,locale) VALUES ('passkey@example.test','unused','active',now(),'en') RETURNING id")
            .fetch_one(&db.pool).await.unwrap();
        let pair = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let public = pair.public_key_raw();
        let signing = rustls::crypto::aws_lc_rs::sign::any_supported_type(
            &rustls::pki_types::PrivatePkcs8KeyDer::from(pair.serialize_der()).into(),
        )
        .unwrap()
        .choose_scheme(&[rustls::SignatureScheme::ECDSA_NISTP256_SHA256])
        .unwrap();
        let id = account.as_bytes();
        let registered = json!({"cred": {
            "cred_id": b64.encode(id), "cred": {"type_":"ES256","key":{"EC_EC2":{
                "curve":"SECP256R1","x":b64.encode(&public[1..33]),"y":b64.encode(&public[33..])}}},
            "counter":0,"user_verified":true,"backup_eligible":false,"backup_state":false,
            "registration_policy":"required","extensions":{},"attestation":{"data":"None","metadata":"None"},
            "attestation_format":"none"
        }});
        sqlx::query(
            "INSERT INTO account_passkeys(account_id,credential_id,credential) VALUES ($1,$2,$3)",
        )
        .bind(account)
        .bind(id.as_slice())
        .bind(registered)
        .execute(&db.pool)
        .await
        .unwrap();
        let app = app(&db, None).await;
        // The anonymous browser binding ends long before a five-minute ceremony.
        sqlx::query(
            "UPDATE web_sessions SET idle_expires_at=clock_timestamp()+interval '20 seconds',
                absolute_expires_at=clock_timestamp()+interval '20 seconds'",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        let post = |path: &str, body: &str, cookie: &str, csrf: &str| {
            let mut request = request(path, body, csrf, true);
            *request.uri_mut() = format!("/{lang}/account/passkeys/{path}").parse().unwrap();
            request
                .headers_mut()
                .insert(header::COOKIE, cookie.parse().unwrap());
            request
        };
        let original = format!("{}={COOKIE}", session::COOKIE_NAME);
        let start = app
            .clone()
            .oneshot(post("authenticate/start", "{}", &original, CSRF))
            .await
            .unwrap();
        assert_eq!(start.status(), StatusCode::OK);
        let cookie = start
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .find(|value| value.starts_with(session::COOKIE_NAME) && !value.contains("Max-Age=0"))
            .expect("fresh anonymous cookie")
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        assert_ne!(cookie, original);
        let start: serde_json::Value =
            serde_json::from_slice(&to_bytes(start.into_body(), 65536).await.unwrap()).unwrap();
        let csrf = start["csrf"]
            .as_str()
            .expect("fresh anonymous CSRF")
            .to_owned();
        assert_ne!(csrf, CSRF);
        let lease_inside_binding: bool = sqlx::query_scalar(
            "SELECT c.expires_at<=least(s.idle_expires_at,s.absolute_expires_at)
                    AND c.expires_at>clock_timestamp()+interval '4 minutes' AND s.account_id IS NULL
             FROM passkey_ceremonies c JOIN web_sessions s ON c.session_hash=sha256(s.csrf_token::bytea)
             WHERE c.purpose='authenticate'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert!(lease_inside_binding);
        assert!(start["options"]["publicKey"]["timeout"].as_i64().unwrap() <= 300_000);
        // Model 30 elapsed seconds, longer than the original browser binding.
        sqlx::query(
            "UPDATE web_sessions SET idle_expires_at=idle_expires_at-interval '30 seconds',
                absolute_expires_at=absolute_expires_at-interval '30 seconds'",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        sqlx::query("UPDATE passkey_ceremonies SET expires_at=expires_at-interval '30 seconds'")
            .execute(&db.pool)
            .await
            .unwrap();
        let client = json!({"type":"webauthn.get","origin":"https://example.test",
            "challenge":start["options"]["publicKey"]["challenge"]})
        .to_string();
        let mut data = Sha256::digest(b"example.test").to_vec();
        data.extend([5, 0, 0, 0, 1]); // User present and verified, signature counter 1.
        let mut signed = data.clone();
        signed.extend(Sha256::digest(client.as_bytes()));
        let finish = json!({"token":start["token"],"credential":{
            "type":"public-key","id":b64.encode(id),"rawId":b64.encode(id),"extensions":{},
            "response":{"userHandle":b64.encode(id),"authenticatorData":b64.encode(data),
            "clientDataJSON":b64.encode(client),"signature":b64.encode(signing.sign(&signed).unwrap())}
        }})
        .to_string();
        // The renewed cookie with the replaced CSRF token is refused and the
        // ceremony stays available for the renewed binding.
        let stale = app
            .clone()
            .oneshot(post("authenticate/finish", &finish, &cookie, CSRF))
            .await
            .unwrap();
        assert_eq!(stale.status(), StatusCode::FORBIDDEN);
        let unconsumed: i64 = sqlx::query_scalar("SELECT count(*) FROM passkey_ceremonies")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(unconsumed, 1);
        let response = app
            .clone()
            .oneshot(post("authenticate/finish", &finish, &cookie, &csrf))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let state: (i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM web_sessions WHERE account_id=$1),
                    (SELECT count(*) FROM security_events WHERE account_id=$1 AND kind='login_succeeded')",
        )
        .bind(account)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(state, (1, 1));
        db.close().await.unwrap();
    }
}

#[tokio::test]
async fn postgres_passkey_renewal_keeps_data_only_within_the_absolute_deadline() {
    // (idle, absolute, whether data and the absolute deadline are kept)
    for (idle, absolute, kept) in [
        ("20 seconds", "1 day", true),
        ("20 seconds", "20 seconds", false),
        ("1 hour", "20 seconds", false),
    ] {
        let db = database::Database::open()
            .await
            .unwrap()
            .expect("PostgreSQL required");
        let app = app(&db, None).await;
        let before: sqlx::types::time::OffsetDateTime = sqlx::query_scalar(
            "UPDATE web_sessions SET data='{\"marker\":true}',
                idle_expires_at=clock_timestamp()+$1::interval,
                absolute_expires_at=clock_timestamp()+$2::interval
             RETURNING absolute_expires_at",
        )
        .bind(idle)
        .bind(absolute)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        let start = app
            .clone()
            .oneshot(request("authenticate/start", "{}", CSRF, true))
            .await
            .unwrap();
        assert_eq!(start.status(), StatusCode::OK, "{idle}/{absolute}");
        let (data, after, long_enough): (serde_json::Value, sqlx::types::time::OffsetDateTime, bool) =
            sqlx::query_as(
                "SELECT data, absolute_expires_at,
                        least(idle_expires_at,absolute_expires_at)>clock_timestamp()+interval '4 minutes'
                 FROM web_sessions WHERE account_id IS NULL",
            )
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert!(long_enough, "{idle}/{absolute}");
        if kept {
            assert_eq!(data, serde_json::json!({"marker": true}));
            assert_eq!(after, before);
        } else {
            assert_eq!(data, serde_json::json!({}));
            assert!(after > before);
        }
        db.close().await.unwrap();
    }
}

#[tokio::test]
async fn postgres_passkey_names_are_owner_scoped() -> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = database::Database::open().await? else {
        return Ok(());
    };
    let mut keys = Vec::new();
    for name in ["first", "second"] {
        let owner: Uuid = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,status,email_verified_at,locale) VALUES ($1,'unused','active',now(),'en') RETURNING id")
            .bind(format!("{name}@example.test")).fetch_one(&db.pool).await?;
        let key: Uuid = sqlx::query_scalar("INSERT INTO account_passkeys(account_id,credential_id,credential) VALUES ($1,$2,'{}') RETURNING id")
            .bind(owner).bind(name.as_bytes()).fetch_one(&db.pool).await?;
        keys.push((owner, key));
    }
    let app = app(&db, Some(keys[0].0)).await;
    let rename = |key: Uuid, label: &str, csrf: &str| {
        let mut req = request(
            &format!("{key}/rename"),
            &format!("_csrf={csrf}&label={label}"),
            csrf,
            true,
        );
        req.headers_mut().insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/x-www-form-urlencoded"),
        );
        app.clone().oneshot(req)
    };
    let key = keys[0].1;
    assert_eq!(
        rename(key, "Home", "bad").await?.status(),
        StatusCode::FORBIDDEN
    );
    for (id, label) in [(keys[1].1, "Home"), (key, "%0A")] {
        assert_eq!(
            rename(id, label, CSRF).await?.status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    let (a, b) = tokio::join!(
        rename(key, "%3CHome%3E", CSRF),
        rename(key, "%3CHome%3E", CSRF)
    );
    let statuses = [a?.status(), b?.status()];
    assert!(statuses.contains(&StatusCode::SEE_OTHER));
    assert!(statuses.contains(&StatusCode::UNPROCESSABLE_ENTITY));
    let response = app
        .clone()
        .oneshot(
            Request::get("/pl/account/passkeys/manage")
                .header(header::COOKIE, format!("{}={COOKIE}", session::COOKIE_NAME))
                .body(Body::empty())?,
        )
        .await?;
    let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
    assert!(html.contains("Home") && !html.contains("<Home>"));
    assert!(html.contains("Jeszcze nie użyto"));
    assert!(!html.contains(&keys[1].1.to_string()));
    sqlx::query("DELETE FROM account_passkeys WHERE id=$1")
        .bind(key)
        .execute(&db.pool)
        .await?;
    assert_eq!(
        rename(key, "Gone", CSRF).await?.status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    db.close().await
}

#[tokio::test]
async fn postgres_passkeys_delivers_confirmed_rotations() -> Result<(), Box<dyn std::error::Error>>
{
    let mut db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let (lost, relay) = crate::login_http::tests::exercise_rotation_commits(&mut db.pool).await?;
    sqlx::raw_sql("CREATE FUNCTION check_destination() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN IF EXISTS (SELECT 1 FROM web_sessions WHERE session_id=NEW.session_id AND data ? 'oauth_return')
THEN RAISE EXCEPTION 'destination still pending'; END IF; RETURN NULL; END $$;
CREATE CONSTRAINT TRIGGER check_destination AFTER UPDATE ON web_sessions
DEFERRABLE INITIALLY DEFERRED FOR EACH ROW WHEN (NEW.account_id IS NOT NULL AND OLD.account_id IS NULL)
EXECUTE FUNCTION check_destination()").execute(&db.pool).await?;
    let (_, result, _) = finish_browser_login(&db, None, None).await;
    assert_eq!(result["location"], RETURN_TARGET);
    assert_eq!(lost.load(std::sync::atomic::Ordering::SeqCst), 1);
    relay.abort();
    db.close().await
}
