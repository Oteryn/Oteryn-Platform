use super::*;
use tower::ServiceExt;
#[path = "reset_test_db.rs"]
pub(crate) mod db;
fn test_router(
    pool: PgPool,
    key: Option<DeliveryKey>,
    sessions: SessionLayer,
    reissue: Enabled,
) -> Router {
    let requests_enabled = key.is_some();
    router(pool, key, sessions, reissue, requests_enabled).layer(Extension(BrowserLogin(true)))
}

#[tokio::test]
async fn browser_forms_csrf_and_limits() -> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = db::Database::open().await? else {
        return Ok(());
    };
    let app = test_router(
        db.pool.clone(),
        Some(DeliveryKey::parse(&"11".repeat(32)).ok_or("key")?),
        SessionLayer::new(db.pool.clone()),
        Enabled(false),
    )
    .layer(Extension(ConnectInfo(
        "127.0.0.1:1234".parse::<SocketAddr>()?,
    )));
    for _ in 0..4 {
        let response = app
            .clone()
            .oneshot(post("/en/forgot-password", "", String::new()))
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action='identity.password_reset_browser_refused'",
    )
    .fetch_one(&db.pool)
    .await?;
    assert!(count <= 1, "anonymous reset audit rows: {count}");
    for lang in ["en", "pl"] {
        let r = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri(format!("/{lang}/forgot-password"))
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(r.status(), StatusCode::OK);
        let cookie = r.headers()["set-cookie"]
            .to_str()?
            .split(';')
            .next()
            .ok_or("missing field")?
            .to_owned();
        let body = String::from_utf8(axum::body::to_bytes(r.into_body(), 100000).await?.to_vec())?;
        assert!(body.contains("type=\"email\""));
        let csrf = body
            .split("name=\"_csrf\" value=\"")
            .nth(1)
            .ok_or("missing field")?
            .split('"')
            .next()
            .ok_or("missing field")?;
        let r = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri(format!("/{lang}/forgot-password"))
                    .header("cookie", &cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(axum::body::Body::from("email=absent%40example.test"))?,
            )
            .await?;
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        for attempt in 0..4 {
            let r = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri(format!("/{lang}/forgot-password"))
                        .header("cookie", &cookie)
                        .header("content-type", "application/x-www-form-urlencoded")
                        .body(axum::body::Body::from(format!(
                            "_csrf={csrf}&email=absent%40example.test"
                        )))?,
                )
                .await?;
            assert_eq!(
                r.status(),
                if attempt < 3 && lang == "en" {
                    StatusCode::FOUND
                } else {
                    StatusCode::TOO_MANY_REQUESTS
                }
            );
        }
    }
    let denied: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action='identity.password_reset_rate_denied'",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(denied, 0);
    db.close().await
}

type TestResult = Result<(), Box<dyn std::error::Error>>;
#[tokio::test]
async fn disabled_reset_is_unreachable_and_unlinked_in_both_languages() -> TestResult {
    const CHILD: &str = "PORTAL_TEST_DISABLED_RESET_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "reset_http::tests::disabled_reset_is_unreachable_and_unlinked_in_both_languages",
            ])
            .env(CHILD, "1")
            .env("OTERYN_ACCOUNT_PASSWORD_RESET", "false")
            .output()?;
        assert!(
            output.status.success(),
            "{} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return Ok(());
    }
    let db = db::Database::open().await?.ok_or("PostgreSQL required")?;
    sqlx::query("UPDATE editorial_pages SET published_at=NULL WHERE page_id IN (SELECT id FROM pages WHERE slug='support')")
        .execute(&db.pool).await?;
    let app =
        configured_router(db.pool.clone()).merge(oteryn_content::pages::router(db.pool.clone()));
    for lang in ["en", "pl"] {
        for (method, route) in [
            ("GET", "forgot-password"),
            ("POST", "forgot-password"),
            ("GET", "reset-password"),
        ] {
            let r = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .method(method)
                        .uri(format!("/{lang}/{route}"))
                        .body(axum::body::Body::empty())?,
                )
                .await?;
            assert_eq!(r.status(), StatusCode::NOT_FOUND);
        }
        let r = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri(format!("/{lang}/support"))
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(r.status(), StatusCode::OK);
        let html = String::from_utf8(axum::body::to_bytes(r.into_body(), 100_000).await?.to_vec())?;
        assert!(!html.contains(&format!("href=\"/{lang}/forgot-password\"")));
    }
    assert_eq!(oteryn_db::outbox::counts(&db.pool).await?.pending, 0);
    let mut worker = crate::worker::Registry::default();
    crate::reset_delivery::register(&mut worker, db.pool.clone())?;
    assert!(!worker.handles("email.password-reset"));
    db.close().await
}

fn post(path: &str, cookie: &str, body: String) -> axum::http::Request<axum::body::Body> {
    let mut request = axum::http::Request::new(axum::body::Body::from(body));
    *request.method_mut() = axum::http::Method::POST;
    if let Ok(uri) = path.parse() {
        *request.uri_mut() = uri;
    }
    request.headers_mut().insert(
        "content-type",
        axum::http::HeaderValue::from_static("application/x-www-form-urlencoded"),
    );
    if let Ok(value) = cookie.parse() {
        request.headers_mut().insert("cookie", value);
    }
    request
}
#[tokio::test]
async fn browser_reset_success_and_bad_input() -> TestResult {
    let db = db::Database::open().await?.ok_or("PostgreSQL required")?;
    let key = DeliveryKey::parse(&"11".repeat(32)).ok_or("key")?;
    let id:uuid::Uuid=sqlx::query_scalar("INSERT INTO accounts(email,password_hash,locale,status,email_verified_at) VALUES ('browser@example.test','old','en','active',now()) RETURNING id").fetch_one(&db.pool).await?;
    let app = test_router(
        db.pool.clone(),
        Some(key.clone()),
        SessionLayer::new(db.pool.clone()),
        Enabled(false),
    )
    .merge(crate::login_http::router(
        db.pool.clone(),
        true,
        SessionLayer::new(db.pool.clone()),
    ))
    .layer(Extension(ConnectInfo(
        "127.0.0.2:2345".parse::<SocketAddr>()?,
    )));
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/en/forgot-password")
                .body(axum::body::Body::empty())?,
        )
        .await?;
    let cookie = response.headers()["set-cookie"]
        .to_str()?
        .split(';')
        .next()
        .ok_or("cookie")?
        .to_owned();
    let body = String::from_utf8(
        axum::body::to_bytes(response.into_body(), 100000)
            .await?
            .to_vec(),
    )?;
    let csrf = body
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .ok_or("csrf")?;
    let response = app
        .clone()
        .oneshot(post(
            "/en/forgot-password",
            &cookie,
            format!("_csrf={csrf}&email=browser%40example.test"),
        ))
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    let get_confirmation = |accept: &'static str| {
        axum::http::Request::get("/en/forgot-password")
            .header("cookie", &cookie)
            .header("accept", accept)
            .body(axum::body::Body::empty())
    };
    let refused = app
        .clone()
        .oneshot(get_confirmation("application/x-unknown")?)
        .await?;
    assert_eq!(refused.status(), StatusCode::NOT_ACCEPTABLE);
    let confirmed = app.clone().oneshot(get_confirmation("text/html")?).await?;
    assert_eq!(confirmed.status(), StatusCode::OK);
    let confirmed = axum::body::to_bytes(confirmed.into_body(), 100000).await?;
    assert!(std::str::from_utf8(&confirmed)?.contains(&text(Language::En, "reset-notice")));
    let payload: serde_json::Value =
        sqlx::query_scalar("SELECT payload FROM outbox WHERE kind='email.password-reset'")
            .fetch_one(&db.pool)
            .await?;
    let token = key
        .open(&serde_json::from_value::<Vec<u8>>(
            payload["ciphertext"].clone(),
        )?)
        .ok_or("ciphertext")?;
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri(format!("/en/reset-password/{token}"))
                .header("cookie", &cookie)
                .body(axum::body::Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(
        axum::body::to_bytes(response.into_body(), 100000)
            .await?
            .to_vec(),
    )?;
    assert!(html.contains("autocomplete=\"new-password\""));
    assert!(html.contains(&token));
    for (password, breached) in [
        ("a long new password", false),
        ("breached reset password", true),
    ] {
        let digest = oteryn_identity::breach::sha1_hex(password);
        let suffixes: Vec<&str> = if breached {
            vec![&digest[5..]]
        } else {
            Vec::new()
        };
        sqlx::query("INSERT INTO registration_password_ranges(prefix,suffixes,expires_at,complete,complete_xact) VALUES($1,$2,now()+interval '1 hour',true,pg_current_xact_id()) ON CONFLICT(prefix) DO UPDATE SET suffixes=$2,expires_at=now()+interval '1 hour',complete=true,complete_xact=pg_current_xact_id()")
            .bind(&digest[..5])
            .bind(suffixes)
            .execute(&db.pool)
            .await?;
    }
    for password in ["short", "breached+reset+password", "a+long+new+password"] {
        let response=app.clone().oneshot(post("/en/reset-password",&cookie,format!("_csrf={csrf}&email=browser%40example.test&token={token}&password={password}&password_confirmation={password}"))).await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        if password != "a+long+new+password" {
            assert_eq!(
                response.headers()["location"],
                format!("/en/reset-password/{token}")
            );
            let response = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .uri(format!("/en/reset-password/{token}"))
                        .header("cookie", &cookie)
                        .body(axum::body::Body::empty())?,
                )
                .await?;
            let html = String::from_utf8(
                axum::body::to_bytes(response.into_body(), 100000)
                    .await?
                    .to_vec(),
            )?;
            // A breached password gets its own message; the link stays usable.
            assert_eq!(
                html.contains("appears in known data breaches"),
                password != "short"
            );
        } else {
            assert_eq!(response.headers()["location"], "/en/login");
            // Delay applying this response while another tab signs in.
            let (guest, login_html) = reissue_browser(&app, "/en/login").await?;
            let login_csrf = reissue_field(&login_html, "_csrf")?;
            let login = app.clone().oneshot(post(
                "/en/login",
                &guest,
                format!("_csrf={login_csrf}&email=browser%40example.test&password=a+long+new+password"),
            )).await?;
            assert_eq!(login.status(), StatusCode::FOUND);
            assert_eq!(login.headers()["location"], "/en/");
            let authenticated = login.headers()["set-cookie"]
                .to_str()?
                .split(';')
                .next()
                .ok_or("cookie")?;
            assert!(!response.headers().contains_key("set-cookie"));
            let browser = app
                .clone()
                .oneshot(
                    axum::http::Request::get("/en/login")
                        .header("cookie", authenticated)
                        .body(axum::body::Body::empty())?,
                )
                .await?;
            assert_eq!(browser.headers()["location"], "/en/");
            let stale = app
                .clone()
                .oneshot(post(
                    "/en/forgot-password",
                    &cookie,
                    format!("_csrf={csrf}&email=browser%40example.test"),
                ))
                .await?;
            assert_eq!(stale.status(), StatusCode::FORBIDDEN);
            assert!(!stale.headers().contains_key("set-cookie"));
        }
    }
    let hash: String = sqlx::query_scalar("SELECT password_hash FROM accounts WHERE id=$1")
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
    assert!(oteryn_identity::password::verify(
        "a long new password",
        &hash
    ));
    db.close().await
}
#[tokio::test]
async fn missing_source_and_cross_origin_deny() -> TestResult {
    let Some(db) = db::Database::open().await? else {
        return Ok(());
    };
    let app = test_router(
        db.pool.clone(),
        Some(DeliveryKey::parse(&"11".repeat(32)).ok_or("key")?),
        SessionLayer::new(db.pool.clone()),
        Enabled(false),
    );
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/pl/forgot-password")
                .body(axum::body::Body::empty())?,
        )
        .await?;
    let cookie = response.headers()["set-cookie"]
        .to_str()?
        .split(';')
        .next()
        .ok_or("cookie")?
        .to_owned();
    let html = String::from_utf8(
        axum::body::to_bytes(response.into_body(), 100000)
            .await?
            .to_vec(),
    )?;
    let csrf = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .ok_or("csrf")?;
    let response = app
        .clone()
        .oneshot(post(
            "/pl/forgot-password",
            &cookie,
            format!("_csrf={csrf}&email=a%40example.test"),
        ))
        .await?;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let mut request = post("/pl/reset-password", &cookie, format!("_csrf={csrf}"));
    request.headers_mut().insert(
        "origin",
        axum::http::HeaderValue::from_static("https://untrusted.example"),
    );
    let response = app.oneshot(request).await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action='identity.password_reset_browser_refused'",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(count, 1);
    db.close().await
}

#[tokio::test]
async fn reset_and_source_limits_and_authenticated_refusal() -> TestResult {
    let Some(db) = db::Database::open().await? else {
        return Ok(());
    };
    let app = test_router(
        db.pool.clone(),
        Some(DeliveryKey::parse(&"11".repeat(32)).ok_or("key")?),
        SessionLayer::new(db.pool.clone()),
        Enabled(false),
    );
    for (source, path, limit) in [
        ("127.0.0.3:1234", "/en/reset-password", 5),
        ("127.0.0.4:1234", "/en/forgot-password", 10),
    ] {
        let app = app
            .clone()
            .layer(Extension(ConnectInfo(source.parse::<SocketAddr>()?)));
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri(path)
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        let cookie = response.headers()["set-cookie"]
            .to_str()?
            .split(';')
            .next()
            .ok_or("cookie")?
            .to_owned();
        let html = String::from_utf8(
            axum::body::to_bytes(response.into_body(), 100000)
                .await?
                .to_vec(),
        )?;
        let csrf = html
            .split("name=\"_csrf\" value=\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .ok_or("csrf")?;
        for n in 0..=limit {
            let email = if limit == 5 {
                "rate%40example.test"
            } else {
                "bad"
            };
            let response = app
                .clone()
                .oneshot(post(path, &cookie, format!("_csrf={csrf}&email={email}")))
                .await?;
            assert_eq!(
                response.status(),
                if n < limit {
                    StatusCode::FOUND
                } else {
                    StatusCode::TOO_MANY_REQUESTS
                }
            );
        }
    }
    let app = app.layer(Extension(ConnectInfo(
        "127.0.0.5:1234".parse::<SocketAddr>()?,
    )));
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/en/forgot-password")
                .body(axum::body::Body::empty())?,
        )
        .await?;
    let cookie = response.headers()["set-cookie"]
        .to_str()?
        .split(';')
        .next()
        .ok_or("cookie")?
        .to_owned();
    let html = String::from_utf8(
        axum::body::to_bytes(response.into_body(), 100000)
            .await?
            .to_vec(),
    )?;
    let csrf = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .ok_or("csrf")?;
    let id:uuid::Uuid=sqlx::query_scalar("INSERT INTO accounts(email,password_hash,locale,status) VALUES ('signed@example.test','unused','en','active') RETURNING id").fetch_one(&db.pool).await?;
    let raw = cookie.split_once('=').ok_or("cookie value")?.1;
    sqlx::query("UPDATE web_sessions SET account_id=$1 WHERE id_hash=$2")
        .bind(id)
        .bind(oteryn_identity::verify::token_hash(raw))
        .execute(&db.pool)
        .await?;
    for path in ["/en/forgot-password", "/en/reset-password"] {
        let response = app
            .clone()
            .oneshot(post(
                path,
                &cookie,
                format!("_csrf={csrf}&email=signed%40example.test"),
            ))
            .await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(response.headers()["location"], "/en/");
    }
    let count:i64=sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action='identity.password_reset_authenticated_refused'").fetch_one(&db.pool).await?;
    assert_eq!(count, 2);
    db.close().await
}

#[tokio::test]
async fn r9_bare_forgot_password_redirects() -> Result<(), Box<dyn std::error::Error>> {
    let db = db::Database::open().await?.ok_or("PostgreSQL required")?;
    let app = test_router(
        db.pool.clone(),
        Some(DeliveryKey::parse(&"11".repeat(32)).ok_or("key")?),
        SessionLayer::new(db.pool.clone()),
        Enabled(false),
    )
    .fallback(oteryn_web::redirects::redirect);
    let response = app
        .oneshot(axum::http::Request::get("/forgot-password").body(axum::body::Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::MOVED_PERMANENTLY);
    assert_eq!(response.headers()["location"], "/pl/forgot-password");
    db.close().await
}

#[tokio::test]
async fn browser_backup_key_reissue() -> TestResult {
    for case in [
        "success",
        "request-during-confirmation",
        "confirmed-key",
        "primary",
        "removed-before-issue",
        "removed",
        "expired",
        "disabled",
    ] {
        let Some(db) = db::Database::open().await? else {
            return Ok(());
        };
        let key = DeliveryKey::parse(&"11".repeat(32)).ok_or("key")?;
        let password = "original password";
        let hash = oteryn_identity::password::hash(password)?;
        let id: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,locale,status,email_verified_at)
             VALUES ('primary@example.test',$1,'en','active',now()) RETURNING id",
        )
        .bind(&hash)
        .fetch_one(&db.pool)
        .await?;
        sqlx::query(
            "INSERT INTO account_backup_emails(account_id,email,verified_at)
             VALUES ($1,'backup@example.test',now())",
        )
        .bind(id)
        .execute(&db.pool)
        .await?;
        let mut keys = oteryn_identity::recovery_key::RecoveryKeys::new(db.pool.clone());
        keys.enabled.0 = true;
        let old = keys.generate(id, password).await?;
        // A reissue never replaces a confirmed key; the other cases hold an
        // unconfirmed key that the reissue replaces.
        if case == "confirmed-key" {
            keys.confirm(id, password, &old).await?;
        }
        let email = if case == "primary" {
            "primary@example.test"
        } else {
            "backup@example.test"
        };
        reset::request(&db.pool, email, &key).await?;
        let payload: serde_json::Value =
            sqlx::query_scalar("SELECT payload FROM outbox WHERE kind='email.password-reset'")
                .fetch_one(&db.pool)
                .await?;
        let token = key
            .open(&serde_json::from_value::<Vec<u8>>(
                payload["ciphertext"].clone(),
            )?)
            .ok_or("recovery email token")?;
        let app = test_router(
            db.pool.clone(),
            Some(key.clone()),
            SessionLayer::new(db.pool.clone()),
            Enabled(case != "disabled"),
        )
        .layer(Extension(ConnectInfo(
            "127.0.0.2:2345".parse::<SocketAddr>()?,
        )));
        let (cookie, html) = reissue_browser(&app, &format!("/en/reset-password/{token}")).await?;
        let csrf = reissue_field(&html, "_csrf")?;
        let start = "/en/reset-password/reissue/start";
        let confirm = "/en/reset-password/reissue/confirm";
        let form =
            serde_urlencoded::to_string([("_csrf", csrf), ("email", email), ("token", &token)])?;
        if case == "removed-before-issue" {
            sqlx::query("DELETE FROM account_backup_emails WHERE account_id=$1")
                .bind(id)
                .execute(&db.pool)
                .await?;
        }
        let response = app
            .clone()
            .oneshot(post(start, &cookie, form.clone()))
            .await?;
        assert_eq!(
            response.status(),
            match case {
                "disabled" => StatusCode::NOT_FOUND,
                "primary" | "removed-before-issue" | "confirmed-key" => {
                    StatusCode::UNPROCESSABLE_ENTITY
                }
                _ => StatusCode::OK,
            },
            "{case}"
        );
        assert_eq!(
            html.contains("formaction=\"/en/reset-password/reissue/start\""),
            case != "disabled"
        );
        if response.status() == StatusCode::OK {
            assert_eq!(response.headers()["cache-control"], "no-store");
            let html = String::from_utf8(
                axum::body::to_bytes(response.into_body(), 100_000)
                    .await?
                    .to_vec(),
            )?;
            let grant = reissue_field(&html, "grant")?;
            let csrf = reissue_field(&html, "_csrf")?;
            let raw = html
                .split("<code>")
                .nth(1)
                .and_then(|s| s.split("</code>").next())
                .ok_or("replacement key")?;
            let old_digest: String = sqlx::query_scalar(
                "SELECT key_hash FROM account_recovery_keys WHERE account_id=$1",
            )
            .bind(id)
            .fetch_one(&db.pool)
            .await?;
            assert!(oteryn_identity::password::verify(
                &oteryn_identity::recovery_key::normalize(&old),
                &old_digest,
            ));
            match case {
                "removed" => {
                    sqlx::query("DELETE FROM account_backup_emails WHERE account_id=$1")
                        .bind(id)
                        .execute(&db.pool)
                        .await?;
                }
                "expired" => {
                    sqlx::query("UPDATE account_password_resets SET key_reissue_expires_at=clock_timestamp() WHERE account_id=$1")
                        .bind(id).execute(&db.pool).await?;
                }
                _ => {
                    let wrong = serde_urlencoded::to_string([
                        ("_csrf", csrf),
                        ("grant", grant),
                        ("recovery_key", &old),
                        ("current_password", password),
                    ])?;
                    let refused = app.clone().oneshot(post(confirm, &cookie, wrong)).await?;
                    assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
                    let retry = String::from_utf8(
                        axum::body::to_bytes(refused.into_body(), 100_000)
                            .await?
                            .to_vec(),
                    )?;
                    assert!(retry.contains("name=\"recovery_key\""));
                    assert!(!retry.contains("<code>"));
                }
            }
            let confirmation = serde_urlencoded::to_string([
                ("_csrf", csrf),
                ("grant", grant),
                ("recovery_key", raw),
                ("current_password", password),
            ])?;
            if case == "request-during-confirmation" {
                // Age the link's issuance as if the owner opened it from an older message.
                sqlx::query("UPDATE account_password_resets SET created_at=clock_timestamp()-interval '61 seconds'")
                    .execute(&db.pool).await?;
                let requester = ForgotBrowser::open(&db.pool, key.clone()).await?;
                requester.request("primary@example.test").await?;
                let tokens = queued_reset_tokens(&db.pool, &key).await?;
                assert_eq!(tokens.len(), 2);
                assert_ne!(tokens[1], token);
            }
            let replaced = matches!(case, "success" | "request-during-confirmation");
            if replaced {
                let (other_cookie, other_html) =
                    reissue_browser(&app, "/en/forgot-password").await?;
                let other_csrf = reissue_field(&other_html, "_csrf")?;
                let other_form = serde_urlencoded::to_string([
                    ("_csrf", other_csrf),
                    ("grant", grant),
                    ("recovery_key", raw),
                    ("current_password", password),
                ])?;
                assert_eq!(
                    app.clone()
                        .oneshot(post(confirm, &other_cookie, other_form))
                        .await?
                        .status(),
                    StatusCode::UNPROCESSABLE_ENTITY
                );
                let attempt = || {
                    app.clone()
                        .oneshot(post(confirm, &cookie, confirmation.clone()))
                };
                let (first, second) = tokio::join!(attempt(), attempt());
                let mut outcomes = [first?.status(), second?.status()];
                outcomes.sort_unstable();
                assert_eq!(outcomes, [StatusCode::OK, StatusCode::UNPROCESSABLE_ENTITY]);
                assert_eq!(
                    app.clone()
                        .oneshot(post(confirm, &cookie, confirmation))
                        .await?
                        .status(),
                    StatusCode::UNPROCESSABLE_ENTITY
                );
                assert_eq!(
                    app.oneshot(post(start, &cookie, form)).await?.status(),
                    StatusCode::UNPROCESSABLE_ENTITY
                );
            } else {
                let response = app.oneshot(post(confirm, &cookie, confirmation)).await?;
                assert_eq!(
                    response.status(),
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "{case}"
                );
            }
            let (digest, current, confirmed): (String, String, bool) = sqlx::query_as(
                "SELECT k.key_hash,a.password_hash,k.confirmed_at IS NOT NULL
                 FROM account_recovery_keys k JOIN accounts a
                 ON a.id=k.account_id WHERE a.id=$1",
            )
            .bind(id)
            .fetch_one(&db.pool)
            .await?;
            assert_eq!(current, hash);
            assert_eq!(confirmed, replaced || case == "confirmed-key", "{case}");
            assert_eq!(digest == old_digest, !replaced, "{case}");
            assert_eq!(
                oteryn_identity::password::verify(
                    &oteryn_identity::recovery_key::normalize(&old),
                    &digest,
                ),
                !replaced
            );
            assert_eq!(
                oteryn_identity::password::verify(
                    &oteryn_identity::recovery_key::normalize(raw),
                    &digest,
                ),
                replaced
            );
        }
        db.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn browser_restarts_backup_reissue_after_lost_response() -> TestResult {
    for lang in ["en", "pl"] {
        let db = db::Database::open().await?.ok_or("PostgreSQL required")?;
        let password = "original password";
        let id: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,locale,status,email_verified_at)
             VALUES ($1,$2,'en','active',now()) RETURNING id",
        )
        .bind(RESET_PRIMARY)
        .bind(oteryn_identity::password::hash(password)?)
        .fetch_one(&db.pool)
        .await?;
        let email = "backup@example.test";
        sqlx::query(
            "INSERT INTO account_backup_emails(account_id,email,verified_at) VALUES($1,$2,now())",
        )
        .bind(id)
        .bind(email)
        .execute(&db.pool)
        .await?;
        let key = DeliveryKey::parse(&"11".repeat(32)).ok_or("key")?;
        let make_app = |ip: &str, enabled| -> Result<Router, Box<dyn std::error::Error>> {
            Ok(test_router(
                db.pool.clone(),
                Some(key.clone()),
                SessionLayer::new(db.pool.clone()),
                Enabled(enabled),
            )
            .layer(Extension(ConnectInfo(ip.parse::<SocketAddr>()?))))
        };
        let app = make_app("127.0.0.2:2345", true)?;
        let forgot = format!("/{lang}/forgot-password");
        let (cookie, html) = reissue_browser(&app, &forgot).await?;
        let request = serde_urlencoded::to_string([
            ("_csrf", reissue_field(&html, "_csrf")?),
            ("email", email),
        ])?;
        assert_eq!(
            app.clone()
                .oneshot(post(&forgot, &cookie, request))
                .await?
                .status(),
            StatusCode::FOUND
        );
        let token = queued_reset_tokens(&db.pool, &key)
            .await?
            .pop()
            .ok_or("reset link")?;
        let link = format!("/{lang}/reset-password/{token}");
        let start = format!("/{lang}/reset-password/reissue/start");
        let confirm = format!("/{lang}/reset-password/reissue/confirm");
        let form = |html: &str, token: &str| -> Result<String, Box<dyn std::error::Error>> {
            Ok(serde_urlencoded::to_string([
                ("_csrf", reissue_field(html, "_csrf")?),
                ("email", email),
                ("token", token),
            ])?)
        };
        let disabled = make_app("127.0.0.2:2345", false)?;
        let (cookie, html) = reissue_browser(&disabled, &link).await?;
        assert!(!html.contains(&start));
        assert_eq!(
            disabled
                .clone()
                .oneshot(post(&start, &cookie, form(&html, &token)?))
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            disabled
                .oneshot(post(&confirm, &cookie, String::new()))
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );

        let (cookie, html) = reissue_browser(&app, &link).await?;
        assert!(html.contains(&format!("formaction=\"{start}\"")));
        let original = app
            .oneshot(post(&start, &cookie, form(&html, &token)?))
            .await?;
        assert_eq!(original.status(), StatusCode::OK);
        assert_eq!(original.headers()["cache-control"], "no-store");
        // Keep the discarded response only to check that its candidate cannot win.
        let original = String::from_utf8(
            axum::body::to_bytes(original.into_body(), 100_000)
                .await?
                .to_vec(),
        )?;
        let window = || {
            use sqlx::types::time::OffsetDateTime;
            sqlx::query_as::<_, (OffsetDateTime, OffsetDateTime)>(
                "SELECT used_at,key_reissue_expires_at FROM account_password_resets WHERE account_id=$1",
            )
            .bind(id)
            .fetch_one(&db.pool)
        };
        let deadline = window().await?;

        // Recreate the router/session layer and reopen the email in the same browser.
        let app = make_app("127.0.0.3:2345", true)?;
        let (other_cookie, other_html) = reissue_browser(&app, &link).await?;
        for (browser, body, expected) in [
            (
                &other_cookie,
                form(&other_html, &token)?,
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                &cookie,
                form(&html, "malformed")?,
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                &cookie,
                format!("email={email}&token={token}"),
                StatusCode::FORBIDDEN,
            ),
        ] {
            assert_eq!(
                app.clone()
                    .oneshot(post(&start, browser, body))
                    .await?
                    .status(),
                expected
            );
        }
        let reopened = app
            .clone()
            .oneshot(
                axum::http::Request::get(&link)
                    .header("cookie", &cookie)
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(reopened.status(), StatusCode::OK);
        let reopened = String::from_utf8(
            axum::body::to_bytes(reopened.into_body(), 100_000)
                .await?
                .to_vec(),
        )?;
        let start_form = form(&reopened, &token)?;
        let retry = app
            .clone()
            .oneshot(post(&start, &cookie, start_form.clone()))
            .await?;
        assert_eq!(
            retry.status(),
            StatusCode::OK,
            "{lang}: restart after lost response"
        );
        assert_eq!(retry.headers()["cache-control"], "no-store");
        assert_eq!(
            window().await?,
            deadline,
            "restart must preserve the spent link and grant expiry"
        );
        assert_eq!(queued_reset_tokens(&db.pool, &key).await?, [token]);
        let retry = String::from_utf8(
            axum::body::to_bytes(retry.into_body(), 100_000)
                .await?
                .to_vec(),
        )?;
        assert!(retry.contains(if lang == "en" {
            "reopen the original link in this browser"
        } else {
            "otwórz pierwotny link w tej przeglądarce"
        }));
        assert!(retry.contains(&format!("href=\"{forgot}\"")));
        let confirmation = |html: &str| -> Result<String, Box<dyn std::error::Error>> {
            let raw = html
                .split_once("<code>")
                .and_then(|(_, part)| part.split_once("</code>"))
                .ok_or("replacement key")?
                .0;
            Ok(serde_urlencoded::to_string([
                ("_csrf", reissue_field(html, "_csrf")?),
                ("grant", reissue_field(html, "grant")?),
                ("recovery_key", raw),
                ("current_password", password),
            ])?)
        };
        let current = confirmation(&retry)?;
        for (body, expected) in [
            (confirmation(&original)?, StatusCode::UNPROCESSABLE_ENTITY),
            (current.clone(), StatusCode::OK),
            (current.clone(), StatusCode::UNPROCESSABLE_ENTITY),
        ] {
            assert_eq!(
                app.clone()
                    .oneshot(post(&confirm, &cookie, body))
                    .await?
                    .status(),
                expected
            );
        }
        assert_eq!(
            app.oneshot(post(&start, &cookie, start_form))
                .await?
                .status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        let digest: String = sqlx::query_scalar(
            "SELECT key_hash FROM account_recovery_keys WHERE account_id=$1 AND confirmed_at IS NOT NULL",
        )
        .bind(id)
        .fetch_one(&db.pool)
        .await?;
        let candidate: ReissueConfirmation = serde_urlencoded::from_str(&current)?;
        assert!(oteryn_identity::password::verify(
            &oteryn_identity::recovery_key::normalize(&candidate.recovery_key),
            &digest,
        ));
        db.close().await?;
    }
    Ok(())
}

fn reissue_field<'a>(html: &'a str, name: &str) -> Result<&'a str, &'static str> {
    html.split(&format!("name=\"{name}\" value=\""))
        .nth(1)
        .and_then(|part| part.split('"').next())
        .ok_or("hidden field")
}

async fn reissue_browser(
    app: &Router,
    path: &str,
) -> Result<(String, String), Box<dyn std::error::Error>> {
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri(path)
                .body(axum::body::Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()["set-cookie"]
        .to_str()?
        .split(';')
        .next()
        .ok_or("cookie")?
        .to_owned();
    let html = String::from_utf8(
        axum::body::to_bytes(response.into_body(), 100_000)
            .await?
            .to_vec(),
    )?;
    Ok((cookie, html))
}

pub(crate) struct ForgotBrowser {
    app: Router,
    cookie: String,
    csrf: String,
}

impl ForgotBrowser {
    pub(crate) async fn open(
        pool: &PgPool,
        key: DeliveryKey,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let app = test_router(
            pool.clone(),
            Some(key),
            SessionLayer::new(pool.clone()),
            Enabled(false),
        )
        .layer(Extension(ConnectInfo(
            "127.0.0.2:2345".parse::<SocketAddr>()?,
        )));
        let (cookie, html) = reissue_browser(&app, "/en/forgot-password").await?;
        let csrf = reissue_field(&html, "_csrf")?.to_owned();
        Ok(Self { app, cookie, csrf })
    }

    pub(crate) async fn request(&self, email: &str) -> TestResult {
        let response = self
            .app
            .clone()
            .oneshot(post(
                "/en/forgot-password",
                &self.cookie,
                format!("_csrf={}&email={}", self.csrf, email.replace('@', "%40")),
            ))
            .await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(response.headers()["location"], "/en/forgot-password");
        let response = self
            .app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/en/forgot-password")
                    .header("cookie", &self.cookie)
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(
            axum::body::to_bytes(response.into_body(), 100000)
                .await?
                .to_vec(),
        )?;
        assert!(html.contains(
            "<p role=\"status\">If an account exists for that email, a password reset link has been sent.</p>"
        ));
        Ok(())
    }
}

pub(crate) const RESET_PRIMARY: &str = "resend@example.test";

pub(crate) async fn resend_account(pool: &PgPool) -> Result<uuid::Uuid, sqlx::Error> {
    sqlx::query_scalar("INSERT INTO accounts(email,password_hash,locale,status,email_verified_at) VALUES ($1,'old','en','active',now()) RETURNING id")
        .bind(RESET_PRIMARY).fetch_one(pool).await
}

pub(crate) async fn queued_reset_tokens(
    pool: &PgPool,
    key: &DeliveryKey,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let payloads: Vec<serde_json::Value> = sqlx::query_scalar(
        "SELECT payload FROM outbox WHERE kind='email.password-reset' ORDER BY created_at,id",
    )
    .fetch_all(pool)
    .await?;
    payloads
        .into_iter()
        .map(|payload| {
            let ciphertext: Vec<u8> = serde_json::from_value(payload["ciphertext"].clone())?;
            key.open(&ciphertext)
                .ok_or_else(|| "invalid delivery ciphertext".into())
        })
        .collect()
}

pub(crate) async fn assert_replacement_is_single_use(
    pool: &PgPool,
    key: &DeliveryKey,
    original: &str,
    recipient: &str,
) -> TestResult {
    let tokens = queued_reset_tokens(pool, key).await?;
    assert_eq!(tokens.len(), 2, "expected a new queued reset");
    assert_eq!(tokens[0], original);
    assert_ne!(tokens[1], original);
    let stored: String = sqlx::query_scalar("SELECT recovery_email FROM account_password_resets")
        .fetch_one(pool)
        .await?;
    assert_eq!(stored, recipient);

    assert_reset_completions(
        pool,
        &[
            (RESET_PRIMARY, original, reset::Completion::Refused),
            (recipient, &tokens[1], reset::Completion::Completed),
            (recipient, &tokens[1], reset::Completion::Refused),
        ],
    )
    .await
}

pub(crate) async fn assert_reset_completions(
    pool: &PgPool,
    cases: &[(&str, &str, reset::Completion)],
) -> TestResult {
    let password = "a long replacement password";
    let digest = oteryn_identity::breach::sha1_hex(password);
    sqlx::query("INSERT INTO registration_password_ranges(prefix,suffixes,expires_at,complete,complete_xact) VALUES($1,ARRAY[]::text[],now()+interval '1 hour',true,pg_current_xact_id())")
        .bind(&digest[..5]).execute(pool).await?;
    for &(email, token, expected) in cases {
        let input = Input {
            email: email.into(),
            token: token.into(),
            password: password.into(),
            password_confirmation: password.into(),
        };
        assert_eq!(reset::complete(pool, input).await?, expected);
    }
    Ok(())
}

#[tokio::test]
async fn forgot_password_replaces_unclaimed_link_after_cooldown() -> TestResult {
    let db = db::Database::open().await?.ok_or("PostgreSQL required")?;
    let id = resend_account(&db.pool).await?;
    let key = DeliveryKey::parse(&"11".repeat(32)).ok_or("key")?;
    let browser = ForgotBrowser::open(&db.pool, key.clone()).await?;
    browser.request("unknown@example.test").await?;
    assert!(queued_reset_tokens(&db.pool, &key).await?.is_empty());
    browser.request(RESET_PRIMARY).await?;
    let original = queued_reset_tokens(&db.pool, &key)
        .await?
        .pop()
        .ok_or("missing reset")?;
    browser.request(RESET_PRIMARY).await?;
    assert_eq!(
        queued_reset_tokens(&db.pool, &key).await?,
        std::slice::from_ref(&original)
    );
    sqlx::query(
        "WITH aged AS (
            UPDATE account_password_resets SET created_at=clock_timestamp()-interval '61 seconds'
            WHERE account_id=$1 RETURNING created_at
         )
         UPDATE outbox SET mail_reset_issued_at=aged.created_at
         FROM aged WHERE kind='email.password-reset'",
    )
    .bind(id)
    .execute(&db.pool)
    .await?;
    browser.request(RESET_PRIMARY).await?;
    assert_replacement_is_single_use(&db.pool, &key, &original, RESET_PRIMARY).await?;
    db.close().await
}

#[tokio::test]
async fn forgot_password_replaces_primary_link_through_verified_backup() -> TestResult {
    let db = db::Database::open().await?.ok_or("PostgreSQL required")?;
    let id = resend_account(&db.pool).await?;
    let backup = "backup@example.test";
    sqlx::query("INSERT INTO account_backup_emails(account_id,email,verified_at) VALUES($1,$2,clock_timestamp()+interval '1 hour')")
        .bind(id).bind(backup).execute(&db.pool).await?;
    let key = DeliveryKey::parse(&"11".repeat(32)).ok_or("key")?;
    let browser = ForgotBrowser::open(&db.pool, key.clone()).await?;
    browser.request(RESET_PRIMARY).await?;
    let original = queued_reset_tokens(&db.pool, &key)
        .await?
        .pop()
        .ok_or("missing reset")?;
    browser.request(backup).await?;
    assert_eq!(
        queued_reset_tokens(&db.pool, &key).await?,
        std::slice::from_ref(&original)
    );
    sqlx::query(
        "UPDATE account_backup_emails SET verified_at=clock_timestamp() WHERE account_id=$1",
    )
    .bind(id)
    .execute(&db.pool)
    .await?;
    browser.request(backup).await?;
    browser.request(RESET_PRIMARY).await?;
    assert_replacement_is_single_use(&db.pool, &key, &original, backup).await?;
    db.close().await
}

#[tokio::test]
async fn r2_offline_mail_refuses_new_issuance_but_keeps_existing_reset_links() -> TestResult {
    use axum::{body::Body, http::Request};
    let db = db::Database::open().await?.ok_or("PostgreSQL required")?;
    let key = DeliveryKey::parse(&"11".repeat(32)).ok_or("key")?;
    resend_account(&db.pool).await?;
    reset::request(&db.pool, RESET_PRIMARY, &key).await?;
    let token = queued_reset_tokens(&db.pool, &key)
        .await?
        .pop()
        .ok_or("reset issuance")?;
    let app = test_router(
        db.pool.clone(),
        None,
        SessionLayer::new(db.pool.clone()),
        Enabled(false),
    )
    .layer(Extension(ConnectInfo(
        "127.0.0.2:2345".parse::<SocketAddr>()?,
    )));
    let link = format!("/en/reset-password/{token}");
    let (cookie, html) = reissue_browser(&app, &link).await?;
    let csrf = reissue_field(&html, "_csrf")?;
    for prefix in ["", "/en", "/pl"] {
        let path = format!("{prefix}/forgot-password");
        let response = app
            .clone()
            .oneshot(Request::post(&path).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let response = app
            .clone()
            .oneshot(post(
                &path,
                &cookie,
                format!("_csrf={csrf}&email=resend%40example.test"),
            ))
            .await?;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
    let password = "a long offline reset password";
    let digest = oteryn_identity::breach::sha1_hex(password);
    sqlx::query("INSERT INTO registration_password_ranges(prefix,suffixes,expires_at,complete,complete_xact) VALUES($1,ARRAY[]::text[],now()+interval '1 hour',true,pg_current_xact_id())")
        .bind(&digest[..5]).execute(&db.pool).await?;
    let encoded = password.replace(' ', "+");
    let body = format!(
        "email=resend%40example.test&token={token}&password={encoded}&password_confirmation={encoded}"
    );
    let blocked = app
        .clone()
        .oneshot(post("/en/reset-password", &cookie, body.clone()))
        .await?;
    assert_eq!(blocked.status(), StatusCode::FORBIDDEN);
    let success = app
        .oneshot(post(
            "/en/reset-password",
            &cookie,
            format!("_csrf={csrf}&{body}"),
        ))
        .await?;
    assert_eq!(success.status(), StatusCode::FOUND);
    assert_eq!(success.headers()["location"], "/en/login");
    assert!(queued_reset_tokens(&db.pool, &key).await? == vec![token]);
    db.close().await
}

#[tokio::test]
async fn forgot_password_replaces_cancelled_never_claimed_link() -> TestResult {
    let db = db::Database::open().await?.ok_or("PostgreSQL required")?;
    let id = resend_account(&db.pool).await?;
    let key = DeliveryKey::parse(&"11".repeat(32)).ok_or("key")?;
    let browser = ForgotBrowser::open(&db.pool, key.clone()).await?;
    browser.request(RESET_PRIMARY).await?;
    let original = queued_reset_tokens(&db.pool, &key)
        .await?
        .pop()
        .ok_or("missing reset")?;
    sqlx::query("WITH aged AS (
            UPDATE account_password_resets SET created_at=clock_timestamp()-interval '61 seconds'
            WHERE account_id=$1 RETURNING created_at
         )
         UPDATE outbox SET mail_reset_issued_at=aged.created_at, state='dead', mail_cancelled_at=now()
         FROM aged WHERE kind='email.password-reset' AND attempts=0")
        .bind(id).execute(&db.pool).await?;
    browser.request(RESET_PRIMARY).await?;
    assert_replacement_is_single_use(&db.pool, &key, &original, RESET_PRIMARY).await?;
    db.close().await
}

#[tokio::test]
async fn browser_reset_accepts_canonical_origin_and_completes_with_login_disabled() -> TestResult {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, header},
    };
    let db = db::Database::open().await?.ok_or("PostgreSQL required")?;
    resend_account(&db.pool).await?;
    let key = DeliveryKey::parse(&"11".repeat(32)).ok_or("key")?;
    let mut sessions = SessionLayer::new(db.pool.clone());
    sessions.csrf.trusted_origins = oteryn_notify::smtp::public_origin("https://portal.example/")
        .into_iter()
        .collect();
    let app = router(
        db.pool.clone(),
        Some(key.clone()),
        sessions,
        Enabled(true),
        true,
    )
    .layer(Extension(BrowserLogin(false)))
    .layer(Extension(ConnectInfo(
        "127.0.0.2:2345".parse::<SocketAddr>()?,
    )));
    let (cookie, html) = reissue_browser(&app, "/pl/forgot-password").await?;
    assert!(!html.contains("href=\"/pl/login\""));
    let csrf = reissue_field(&html, "_csrf")?;
    for (origin, expected) in [
        ("https://external.example", StatusCode::FORBIDDEN),
        ("https://portal.example", StatusCode::FOUND),
    ] {
        let mut request = post(
            "/pl/forgot-password",
            &cookie,
            format!("_csrf={csrf}&email=resend%40example.test"),
        );
        request
            .headers_mut()
            .insert(header::ORIGIN, origin.parse()?);
        assert_eq!(app.clone().oneshot(request).await?.status(), expected);
    }
    let tokens = queued_reset_tokens(&db.pool, &key).await?;
    assert_eq!(tokens.len(), 1);
    let token = &tokens[0];
    let (cookie, html) = reissue_browser(&app, &format!("/pl/reset-password/{token}")).await?;
    assert!(!html.contains("href=\"/pl/login\""));
    let csrf = reissue_field(&html, "_csrf")?;
    let password = "a long replacement password";
    let digest = oteryn_identity::breach::sha1_hex(password);
    sqlx::query("INSERT INTO registration_password_ranges(prefix,suffixes,expires_at,complete,complete_xact) VALUES($1,ARRAY[]::text[],now()+interval '1 hour',true,pg_current_xact_id())")
        .bind(&digest[..5]).execute(&db.pool).await?;
    let form = format!(
        "_csrf={csrf}&email=resend%40example.test&token={token}&password=a+long+replacement+password&password_confirmation=a+long+replacement+password"
    );
    let response = app
        .oneshot(
            Request::post("/pl/reset-password")
                .header(header::ORIGIN, "https://portal.example")
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(form))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert!(!response.headers().contains_key(header::LOCATION));
    let html = String::from_utf8(to_bytes(response.into_body(), 100000).await?.to_vec())?;
    assert!(html.contains("Twoje hasło zostało zresetowane."));
    assert!(!html.contains(token));
    db.close().await
}

#[tokio::test]
async fn forgot_password_ignores_unusable_backup_proof_on_primary() -> TestResult {
    let db = db::Database::open().await?.ok_or("PostgreSQL required")?;
    let id = resend_account(&db.pool).await?;
    let backup = "backup@example.test";
    sqlx::query("INSERT INTO account_backup_emails(account_id,email,verified_at) VALUES($1,$2,clock_timestamp())")
        .bind(id).bind(backup).execute(&db.pool).await?;
    let key = DeliveryKey::parse(&"11".repeat(32)).ok_or("key")?;
    let browser = ForgotBrowser::open(&db.pool, key.clone()).await?;
    browser.request(backup).await?;
    let original = queued_reset_tokens(&db.pool, &key)
        .await?
        .pop()
        .ok_or("missing reset")?;
    let claims = oteryn_db::outbox::claim(&db.pool, 1, 60).await?;
    let [claim] = claims.as_slice() else {
        return Err("expected one live claim".into());
    };

    browser.request(RESET_PRIMARY).await?;
    assert_eq!(
        queued_reset_tokens(&db.pool, &key).await?,
        std::slice::from_ref(&original)
    );
    sqlx::query("DELETE FROM account_backup_emails WHERE account_id=$1")
        .bind(id)
        .execute(&db.pool)
        .await?;
    browser.request(RESET_PRIMARY).await?;
    // Switching channels does not mutate the worker's live claim.
    assert!(oteryn_db::outbox::finish(&db.pool, claim, None, false).await?);
    assert_replacement_is_single_use(&db.pool, &key, &original, RESET_PRIMARY).await?;
    db.close().await
}

#[tokio::test]
async fn staff_cancelled_legacy_reset_can_be_resent_in_both_locales() -> TestResult {
    use axum::{body::Body, http::Request};
    use oteryn_admin::web::{PanelConfig, PortalIdentity};

    let db = db::Database::open().await?.ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let key = DeliveryKey::parse(&"11".repeat(32)).ok_or("key")?;
    let staff: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,locale,status,email_verified_at)
         VALUES('staff@example.test','fixture','en','active',now()) RETURNING id",
    )
    .fetch_one(pool)
    .await?;
    let role: uuid::Uuid =
        sqlx::query_scalar("INSERT INTO roles(key) VALUES('mail_operator') RETURNING id")
            .fetch_one(pool)
            .await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
        .bind(staff)
        .bind(role)
        .execute(pool)
        .await?;
    sqlx::query(
        "INSERT INTO role_permissions(role_id,permission) VALUES
         ($1,'admin.access'),($1,'mail.outbox.view')",
    )
    .bind(role)
    .execute(pool)
    .await?;
    let admin = |admin_panel| {
        let identity = PortalIdentity::configured_from(pool.clone(), &|name| {
            (name == "OTERYN_MFA_KEY").then(|| "07".repeat(32))
        });
        oteryn_admin::web::router(
            pool.clone(),
            PanelConfig {
                admin_panel,
                host: "staff.example.test".into(),
            },
            identity.clone(),
            identity,
        )
    };
    let outbox = "/admin/mail-outbox";
    let staff_request = |path: &str| {
        Request::builder()
            .uri(path)
            .header("host", "staff.example.test")
            .header("origin", "https://staff.example.test")
    };

    for (lang, source) in [("en", 2), ("pl", 3)] {
        let public = |request_enabled| {
            router(
                pool.clone(),
                Some(key.clone()),
                SessionLayer::new(pool.clone()),
                Enabled(true),
                request_enabled,
            )
            .layer(Extension(BrowserLogin(true)))
            .layer(Extension(ConnectInfo(SocketAddr::from((
                [127, 0, 0, source],
                1234,
            )))))
        };
        let recovery = format!("/{lang}/forgot-password");
        let (cookie, form) = reissue_browser(&public(true), &recovery).await?;
        let csrf = reissue_field(&form, "_csrf")?;
        let (staff_cookie, staff_form) = reissue_browser(&public(true), &recovery).await?;
        let staff_csrf = reissue_field(&staff_form, "_csrf")?;
        crate::test_staff::browser(pool, staff, &staff_cookie).await?;

        let email = format!("{lang}@example.test");
        let account: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,locale,status,email_verified_at)
             VALUES($1,'fixture',$2,'active',now()) RETURNING id",
        )
        .bind(&email)
        .bind(lang)
        .fetch_one(pool)
        .await?;
        let request = || post(&recovery, &cookie, format!("_csrf={csrf}&email={email}"));
        assert_eq!(
            public(false).oneshot(request()).await?.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        let reissue = format!("/{lang}/reset-password/reissue/start");
        for enabled in [false, true] {
            let response = public(enabled)
                .oneshot(post(
                    &reissue,
                    &cookie,
                    format!("_csrf={csrf}&email=invalid"),
                ))
                .await?;
            assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
            let html = String::from_utf8(
                axum::body::to_bytes(response.into_body(), 100_000)
                    .await?
                    .to_vec(),
            )?;
            assert_eq!(html.contains(&format!("href=\"{recovery}\"")), enabled);
        }
        sqlx::query("ALTER TABLE outbox DISABLE TRIGGER capture_mail_reset_issuance")
            .execute(pool)
            .await?;
        assert_eq!(
            public(true).oneshot(request()).await?.status(),
            StatusCode::FOUND
        );
        sqlx::query("ALTER TABLE outbox ENABLE TRIGGER capture_mail_reset_issuance")
            .execute(pool)
            .await?;
        let job: uuid::Uuid = sqlx::query_scalar(
            "SELECT id FROM outbox WHERE kind='email.password-reset'
             AND payload->>'account_id'=$1::uuid::text AND mail_reset_issued_at IS NULL",
        )
        .bind(account)
        .fetch_one(pool)
        .await?;
        let cancel = |csrf: &str, id: &str| {
            let filters = format!("lang={lang}");
            staff_request("/admin/mail-outbox/cancel")
                .method("POST")
                .header("cookie", &staff_cookie)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(serde_urlencoded::to_string([
                    ("_csrf", csrf),
                    ("id", id),
                    ("attempts", "0"),
                    ("filters", &filters),
                ])?))
                .map_err(Box::<dyn std::error::Error>::from)
        };
        let job_id = job.to_string();
        let denied = admin(false).oneshot(cancel(staff_csrf, &job_id)?).await?;
        assert_eq!(denied.status(), StatusCode::NOT_FOUND);
        let denied = admin(true).oneshot(cancel(staff_csrf, &job_id)?).await?;
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
        sqlx::query(
            "INSERT INTO role_permissions(role_id,permission) VALUES($1,'mail.outbox.cancel')",
        )
        .bind(role)
        .execute(pool)
        .await?;
        for (csrf, id, status) in [
            ("bad", job_id.as_str(), StatusCode::FORBIDDEN),
            (staff_csrf, "bad", StatusCode::BAD_REQUEST),
            (staff_csrf, job_id.as_str(), StatusCode::SEE_OTHER),
            (staff_csrf, job_id.as_str(), StatusCode::CONFLICT),
        ] {
            assert_eq!(
                admin(true).oneshot(cancel(csrf, id)?).await?.status(),
                status
            );
        }
        sqlx::query(
            "DELETE FROM role_permissions WHERE role_id=$1 AND permission='mail.outbox.cancel'",
        )
        .bind(role)
        .execute(pool)
        .await?;
        let original: Vec<u8> = sqlx::query_scalar(
            "UPDATE account_password_resets SET created_at=now()-interval '61 seconds'
             WHERE account_id=$1 RETURNING token_hash",
        )
        .bind(account)
        .fetch_one(pool)
        .await?;
        assert_eq!(
            public(true).oneshot(request()).await?.status(),
            StatusCode::FOUND
        );
        let (fresh, pending, cancelled): (Vec<u8>, i64, i64) = sqlx::query_as(
            "SELECT r.token_hash, count(*) FILTER (WHERE m.state='pending' AND o.mail_reset_issued_at=r.created_at),
                    count(*) FILTER (WHERE m.state='cancelled' AND o.mail_reset_issued_at IS NOT NULL)
             FROM outbox o JOIN admin_mail_outbox m ON m.id=o.id
             JOIN account_password_resets r ON o.payload->>'account_id'=r.account_id::text
             WHERE r.account_id=$1 GROUP BY r.token_hash",
        )
        .bind(account)
        .fetch_one(pool)
        .await?;
        assert_ne!(fresh, original);
        assert_eq!((pending, cancelled), (1, 1));
        let audited: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_log WHERE actor=$1 AND action='mail.outbox.cancelled' AND target=$2",
        )
        .bind(staff)
        .bind(&job_id)
        .fetch_one(pool)
        .await?;
        assert_eq!(audited, 1);
        let list = admin(true)
            .oneshot(
                staff_request(&format!("{outbox}?lang={lang}&kind=email.password-reset"))
                    .header("cookie", staff_cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(list.status(), StatusCode::OK);
        let html = String::from_utf8(
            axum::body::to_bytes(list.into_body(), 100_000)
                .await?
                .to_vec(),
        )?;
        assert!(html.contains(&format!("<html lang=\"{lang}\"")));
        assert!(html.contains(&format!("data-job-id=\"{job}\" data-state=\"cancelled\"")));
        assert!(!html.contains(&email));
    }
    db.close().await
}

#[tokio::test]
async fn postgres_reset_email_budget_spans_sources_and_locales() -> TestResult {
    let Some(db) = db::Database::open().await? else {
        return Ok(());
    };
    sqlx::query("CREATE FUNCTION clock_timestamp() RETURNS timestamptz LANGUAGE sql AS 'SELECT instant FROM audit_rate_clock'").execute(&db.pool).await?;
    let password = "a long reset password";
    let digest = oteryn_identity::breach::sha1_hex(password);
    sqlx::query("INSERT INTO registration_password_ranges(prefix,suffixes,expires_at,complete,complete_xact) VALUES($1,ARRAY[]::text[],now()+interval '1 hour',true,pg_current_xact_id())")
        .bind(&digest[..5]).execute(&db.pool).await?;
    for n in 1..=12 {
        let app = test_router(
            db.pool.clone(),
            Some(DeliveryKey::parse(&"11".repeat(32)).ok_or("key")?),
            SessionLayer::new(db.pool.clone()),
            Enabled(false),
        )
        .layer(Extension(ConnectInfo(SocketAddr::from((
            [192, 0, 2, n],
            1234,
        )))));
        let (path, email) = if n % 2 == 0 {
            ("/pl/reset-password", "%20PERSON%40example.test%20")
        } else {
            ("/en/reset-password", "person%40example.test")
        };
        let (cookie, html) = reissue_browser(&app, path).await?;
        let csrf = reissue_field(&html, "_csrf")?;
        let email = if n == 12 {
            "another%40example.test"
        } else {
            email
        };
        let token = "1".repeat(64);
        let body = format!(
            "_csrf={csrf}&email={email}&token={token}&password={password}&password_confirmation={password}"
        );
        let response = app.oneshot(post(path, &cookie, body)).await?;
        assert_eq!(
            response.status(),
            if n == 11 {
                StatusCode::TOO_MANY_REQUESTS
            } else {
                StatusCode::FOUND
            }
        );
    }
    db.close().await
}
