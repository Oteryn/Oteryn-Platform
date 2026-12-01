use super::*;
use tower::ServiceExt;
#[path = "reset_test_db.rs"]
pub(crate) mod db;
#[tokio::test]
async fn browser_forms_csrf_and_limits() -> Result<(), Box<dyn std::error::Error>> {
    let Some(db) = db::Database::open().await? else {
        return Ok(());
    };
    let app = router(
        db.pool.clone(),
        DeliveryKey::parse(&"11".repeat(32)).ok_or("key")?,
        SessionLayer::new(db.pool.clone()),
        Enabled(false),
        true,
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
    let Some(db) = db::Database::open().await? else {
        return Ok(());
    };
    let key = DeliveryKey::parse(&"11".repeat(32)).ok_or("key")?;
    let id:uuid::Uuid=sqlx::query_scalar("INSERT INTO accounts(email,password_hash,locale,status,email_verified_at) VALUES ('browser@example.test','old','en','active',now()) RETURNING id").fetch_one(&db.pool).await?;
    let app = router(
        db.pool.clone(),
        key.clone(),
        SessionLayer::new(db.pool.clone()),
        Enabled(false),
        true,
    )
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
            assert!(
                response.headers()["set-cookie"]
                    .to_str()?
                    .contains("Max-Age=0")
            );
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
    let app = router(
        db.pool.clone(),
        DeliveryKey::parse(&"11".repeat(32)).ok_or("key")?,
        SessionLayer::new(db.pool.clone()),
        Enabled(false),
        true,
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
    let app = router(
        db.pool.clone(),
        DeliveryKey::parse(&"11".repeat(32)).ok_or("key")?,
        SessionLayer::new(db.pool.clone()),
        Enabled(false),
        true,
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
    let app = router(
        db.pool.clone(),
        DeliveryKey::parse(&"11".repeat(32)).ok_or("key")?,
        SessionLayer::new(db.pool.clone()),
        Enabled(false),
        true,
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
        keys.confirm(id, password, &old).await?;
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
        let app = router(
            db.pool.clone(),
            key,
            SessionLayer::new(db.pool.clone()),
            Enabled(case != "disabled"),
            true,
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
                "primary" | "removed-before-issue" => StatusCode::UNPROCESSABLE_ENTITY,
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
                "SELECT key_hash FROM account_recovery_keys WHERE account_id=$1 AND confirmed_at IS NOT NULL",
            ).bind(id).fetch_one(&db.pool).await?;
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
            ])?;
            let replaced = case == "success";
            if replaced {
                let (other_cookie, other_html) =
                    reissue_browser(&app, "/en/forgot-password").await?;
                let other_csrf = reissue_field(&other_html, "_csrf")?;
                let other_form = serde_urlencoded::to_string([
                    ("_csrf", other_csrf),
                    ("grant", grant),
                    ("recovery_key", raw),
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
            let (digest, current): (String, String) = sqlx::query_as(
                "SELECT k.key_hash,a.password_hash FROM account_recovery_keys k JOIN accounts a
                 ON a.id=k.account_id WHERE a.id=$1 AND k.confirmed_at IS NOT NULL",
            )
            .bind(id)
            .fetch_one(&db.pool)
            .await?;
            assert_eq!(current, hash);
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
        let app = router(
            pool.clone(),
            key,
            SessionLayer::new(pool.clone()),
            Enabled(false),
            true,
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
                key.clone(),
                SessionLayer::new(pool.clone()),
                Enabled(true),
                request_enabled,
            )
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
            StatusCode::NOT_FOUND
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
