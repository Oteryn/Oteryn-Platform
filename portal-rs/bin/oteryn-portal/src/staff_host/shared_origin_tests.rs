use super::*;
use oteryn_identity::{
    AccountId, breach, password,
    recovery_key::{Enabled, RecoveryKeys},
    reset::DeliveryKey,
};

const CONFIGURED_ORIGIN: &str = "https://staff.example.test:443/";
const ORIGIN: &str = "https://staff.example.test";
const CURRENT: &str = "current test password";
const RESET: &str = "reset test password";
const RECOVERED: &str = "recovered test password";

#[tokio::test]
async fn postgres_shared_origin_login_and_recovery_forms() -> TestResult {
    const CHILD: &str = "SHARED_ORIGIN_BROWSER_TEST_MODE";
    let Ok(mode) = std::env::var(CHILD) else {
        for (mode, panel, auth) in [
            ("shared", "true", "true"),
            ("public", "false", "true"),
            ("disabled", "true", "false"),
        ] {
            let result = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "staff_host::tests::shared_origin_tests::postgres_shared_origin_login_and_recovery_forms",
                    "--exact",
                    "--nocapture",
                ])
                .env(CHILD, mode)
                .env("OTERYN_ADMIN_PANEL", panel)
                .env("OTERYN_ADMIN_HOST", STAFF)
                .env("OTERYN_PUBLIC_ORIGIN", CONFIGURED_ORIGIN)
                .env("OTERYN_ACCOUNT_LOGIN", auth)
                .env("OTERYN_ACCOUNT_MFA", "false")
                .env("OTERYN_ACCOUNT_PASSWORD_RESET", auth)
                .env("OTERYN_ACCOUNT_RECOVERY_KEYS", auth)
                .env("OTERYN_RESET_DELIVERY_KEY", "11".repeat(32))
                .status()?;
            assert!(result.success(), "{mode}");
        }
        return Ok(());
    };
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let mut registry = oteryn_ui::Registry::default();
    registry.registration = true;
    registry.login = std::env::var("OTERYN_ACCOUNT_LOGIN").as_deref() == Ok("true");
    registry.account = true;
    oteryn_identity::navigation::register(&mut registry);
    let app = public_routes(pool.clone())
        .merge(crate::login_http::configured_router(pool.clone()))
        .merge(crate::reset_http::configured_router(pool.clone()));
    let app = crate::mfa_http::configured(app, pool.clone(), None)?;
    let app = app.layer(middleware::from_fn_with_state(
        Shell {
            registry,
            sessions: SessionLayer::new(pool.clone()),
        },
        shell,
    ));
    let app = configured(oteryn_web::secure_public(oteryn_web::register::configured(
        app,
    )))?;

    if mode == "disabled" {
        for lang in ["en", "pl"] {
            let home = get(&app, &format!("/{lang}/")).await?;
            assert_eq!(home.status(), StatusCode::OK);
            let html = to_bytes(home.into_body(), 128 * 1024).await?;
            let html = std::str::from_utf8(&html)?;
            for route in ["login", "forgot-password", "reset-password", "recovery-key"] {
                let path = format!("/{lang}/{route}");
                assert!(!html.contains(&format!("href=\"{path}\"")));
                assert!(!html.contains(&format!("href=\"/{lang}/account/{route}\"")));
                assert_eq!(
                    get(&app, &path).await?.status(),
                    StatusCode::NOT_FOUND,
                    "{path}"
                );
            }
        }
    } else {
        for new_password in [RESET, RECOVERED] {
            let digest = breach::sha1_hex(new_password);
            sqlx::query("INSERT INTO registration_password_ranges(prefix,suffixes,expires_at,complete,complete_xact) VALUES($1,'{}',now()+interval '1 hour',true,pg_current_xact_id())")
                .bind(&digest[..5])
                .execute(pool)
                .await?;
        }
        for lang in ["en", "pl"] {
            exercise_forms(&app, pool, lang).await?;
        }
    }
    db.close().await
}

async fn get(app: &Router, path: &str) -> TestResult<Response> {
    Ok(app
        .clone()
        .oneshot(browser_request(path, STAFF).body(Body::empty())?)
        .await?)
}

async fn submit(
    app: &Router,
    path: &str,
    cookie: &str,
    csrf: &str,
    origin: &str,
    fields: &[(&str, &str)],
) -> TestResult<Response> {
    let body = serde_urlencoded::to_string(
        fields
            .iter()
            .copied()
            .chain(std::iter::once(("_csrf", csrf)))
            .collect::<Vec<_>>(),
    )?;
    Ok(app
        .clone()
        .oneshot(
            browser_request(path, STAFF)
                .method(Method::POST)
                .header(header::COOKIE, cookie)
                .header(header::ORIGIN, origin)
                .header("sec-fetch-site", "same-origin")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(body))?,
        )
        .await?)
}

async fn submit_form(
    app: &Router,
    get_path: &str,
    post_path: &str,
    fields: &[(&str, &str)],
) -> TestResult<(Response, String, String)> {
    let (cookie, csrf, html) = form_page(get(app, get_path).await?).await?;
    assert!(html.contains(&format!("action=\"{post_path}\"")));
    for (origin, token) in [
        ("https://other.example.test", csrf.as_str()),
        (ORIGIN, "invalid"),
    ] {
        let refusal = submit(app, post_path, &cookie, token, origin, fields).await?;
        assert_eq!(refusal.status(), StatusCode::FORBIDDEN, "{post_path}");
    }
    let response = submit(app, post_path, &cookie, &csrf, ORIGIN, fields).await?;
    assert_eq!(response.status(), StatusCode::FOUND, "{post_path}");
    Ok((response, cookie, csrf))
}

async fn exercise_forms(app: &Router, pool: &PgPool, lang: &str) -> TestResult {
    let email = format!("shared-{lang}@example.test");
    let account: AccountId = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'active',$3,now()) RETURNING id",
    )
    .bind(&email)
    .bind(password::hash(CURRENT)?)
    .bind(lang)
    .fetch_one(pool)
    .await?;
    let login = format!("/{lang}/login");
    let fields = [("email", email.as_str()), ("password", CURRENT)];
    let (response, cookie, csrf) = submit_form(app, &login, &login, &fields).await?;
    assert_eq!(response.headers()[header::LOCATION], format!("/{lang}/"));
    assert_ne!(session_cookie(&response)?, cookie);
    let replay = submit(app, &login, &cookie, &csrf, ORIGIN, &fields).await?;
    assert_eq!(replay.status(), StatusCode::FORBIDDEN);
    let sessions: i64 = sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id=$1")
        .bind(account)
        .fetch_one(pool)
        .await?;
    assert_eq!(sessions, 1);

    let forgot = format!("/{lang}/forgot-password");
    let (response, _, _) = submit_form(app, &forgot, &forgot, &[("email", &email)]).await?;
    assert_eq!(response.headers()[header::LOCATION], forgot);
    let payload: serde_json::Value = sqlx::query_scalar(
        "SELECT payload FROM outbox WHERE kind='email.password-reset' AND payload->>'account_id'=$1",
    )
    .bind(account.to_string())
    .fetch_one(pool)
    .await?;
    let token = DeliveryKey::parse(&"11".repeat(32))
        .ok_or("delivery key")?
        .open(&serde_json::from_value::<Vec<u8>>(
            payload["ciphertext"].clone(),
        )?)
        .ok_or("reset token")?;
    let reset = format!("/{lang}/reset-password");
    let link = format!("{reset}/{token}");
    let fields = [
        ("email", email.as_str()),
        ("token", token.as_str()),
        ("password", RESET),
        ("password_confirmation", RESET),
    ];
    let (response, _, _) = submit_form(app, &link, &reset, &fields).await?;
    assert_eq!(response.headers()[header::LOCATION], login);
    let consumed: bool = sqlx::query_scalar(
        "SELECT used_at IS NOT NULL FROM account_password_resets WHERE account_id=$1",
    )
    .bind(account)
    .fetch_one(pool)
    .await?;
    assert!(consumed);
    let (cookie, csrf, _) = form_page(get(app, &reset).await?).await?;
    let replay = submit(app, &reset, &cookie, &csrf, ORIGIN, &fields).await?;
    assert_eq!(replay.status(), StatusCode::FOUND);
    assert_eq!(replay.headers()[header::LOCATION], link);

    let mut keys = RecoveryKeys::new(pool.clone());
    keys.enabled = Enabled(true);
    let key = keys.generate(account, RESET).await?;
    keys.confirm(account, RESET, &key).await?;
    let recover = format!("/{lang}/recovery-key");
    let fields = [
        ("email", email.as_str()),
        ("recovery_key", key.as_str()),
        ("password", RECOVERED),
        ("password_confirmation", RECOVERED),
    ];
    let (response, _, _) = submit_form(app, &recover, &recover, &fields).await?;
    assert_eq!(response.headers()[header::LOCATION], login);
    let (cookie, csrf, _) = form_page(get(app, &recover).await?).await?;
    let replay = submit(app, &recover, &cookie, &csrf, ORIGIN, &fields).await?;
    assert_eq!(replay.status(), StatusCode::FOUND);
    assert_eq!(replay.headers()[header::LOCATION], recover);
    let (hash, consumed): (String, bool) = sqlx::query_as(
        "SELECT a.password_hash,k.used_at IS NOT NULL FROM accounts a JOIN account_recovery_keys k ON k.account_id=a.id WHERE a.id=$1",
    )
    .bind(account)
    .fetch_one(pool)
    .await?;
    assert!(consumed);
    assert!(password::verify(RECOVERED, &hash));
    let changes: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM credential_security_events WHERE account_id=$1 AND kind='password_changed'",
    )
    .bind(account)
    .fetch_one(pool)
    .await?;
    assert_eq!(changes, 2);
    let sessions: i64 = sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id=$1")
        .bind(account)
        .fetch_one(pool)
        .await?;
    assert_eq!(sessions, 0);
    Ok(())
}
