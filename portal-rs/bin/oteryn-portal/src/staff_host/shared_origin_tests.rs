use super::*;
use oteryn_identity::{
    AccountId, breach, password,
    recovery_key::{Enabled, RecoveryKeys},
    reset::DeliveryKey,
};

const CURRENT: &str = "current test password";
const RESET: &str = "reset test password";
const RECOVERED: &str = "recovered test password";

#[tokio::test]
async fn postgres_shared_origin_login_and_recovery_forms() -> TestResult {
    const CHILD: &str = "SHARED_ORIGIN_BROWSER_TEST_MODE";
    let Ok(mode) = std::env::var(CHILD) else {
        for (mode, panel, auth, host, origin) in [
            (
                "shared",
                "true",
                "true",
                STAFF,
                "https://staff.example.test:443/",
            ),
            (
                "public",
                "false",
                "true",
                STAFF,
                "https://staff.example.test:443/",
            ),
            (
                "disabled",
                "true",
                "false",
                STAFF,
                "https://staff.example.test:443/",
            ),
            (
                "shared-http",
                "true",
                "true",
                "localhost",
                "http://localhost",
            ),
            (
                "shared-http-port",
                "true",
                "true",
                "localhost",
                "http://localhost:80/",
            ),
            (
                "public-http",
                "false",
                "true",
                "localhost",
                "http://localhost:80/",
            ),
        ] {
            let http = host == "localhost";
            let result = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "staff_host::tests::shared_origin_tests::postgres_shared_origin_login_and_recovery_forms",
                    "--exact",
                    "--nocapture",
                ])
                .env(CHILD, mode)
                .env("OTERYN_ADMIN_PANEL", panel)
                .env("OTERYN_ADMIN_HOST", host)
                .env("OTERYN_PUBLIC_ORIGIN", origin)
                .env("OTERYN_ACCOUNT_CREDENTIALS", if http { auth } else { "false" })
                .env("OTERYN_ACCOUNT_LOGIN", auth)
                .env("OTERYN_ACCOUNT_MFA", if http && panel == "true" { auth } else { "false" })
                .env("OTERYN_MFA_KEY", "07".repeat(32))
                .env_remove("OTERYN_SMTP_HOST")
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
    let identity = PortalIdentity::configured(pool.clone());
    let app = public_routes(pool.clone())
        .merge(oteryn_admin::web::router(
            pool.clone(),
            PanelConfig::configured()?,
            identity.clone(),
            identity,
        ))
        .merge(crate::credentials_http::configured_router(pool.clone()))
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
    let dashboard = oteryn_admin::web::configured_dashboard_link(pool.clone())?;
    let panel_enabled = std::env::var("OTERYN_ADMIN_PANEL").as_deref() == Ok("true");
    assert_eq!(dashboard.is_some(), panel_enabled);
    let app = if let Some(link) = dashboard {
        app.layer(axum::Extension(link))
    } else {
        app
    };
    let app = configured(oteryn_web::secure_public(oteryn_web::register::configured(
        app,
    )))?;

    let host = std::env::var("OTERYN_ADMIN_HOST")?;
    let mfa_enabled = std::env::var("OTERYN_ACCOUNT_MFA").as_deref() == Ok("true");
    let browser = Browser {
        app: &app,
        host: &host,
        origin: if host == "localhost" {
            "http://localhost"
        } else {
            "https://staff.example.test"
        },
    };
    if mode == "public-http" {
        let panel = browser.get("/admin").await?;
        assert_eq!(panel.status(), StatusCode::NOT_FOUND);
        for lang in ["en", "pl"] {
            let home = browser.get(&format!("/{lang}/")).await?;
            assert_eq!(home.status(), StatusCode::OK);
            let html = to_bytes(home.into_body(), 128 * 1024).await?;
            assert!(!std::str::from_utf8(&html)?.contains("href=\"https://localhost/admin\""));
        }
    }
    if mode == "disabled" {
        for lang in ["en", "pl"] {
            let home = browser.get(&format!("/{lang}/")).await?;
            assert_eq!(home.status(), StatusCode::OK);
            let html = to_bytes(home.into_body(), 128 * 1024).await?;
            let html = std::str::from_utf8(&html)?;
            for route in ["login", "forgot-password", "reset-password", "recovery-key"] {
                let path = format!("/{lang}/{route}");
                assert!(!html.contains(&format!("href=\"{path}\"")));
                assert!(!html.contains(&format!("href=\"/{lang}/account/{route}\"")));
                assert_eq!(
                    browser.get(&path).await?.status(),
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
            exercise_forms(&browser, pool, lang, mfa_enabled).await?;
        }
    }
    db.close().await
}

struct Browser<'a> {
    app: &'a Router,
    host: &'a str,
    origin: &'a str,
}

impl Browser<'_> {
    fn request(&self, path: &str) -> axum::http::request::Builder {
        // Each locale gets an independent browser source for the shared recovery budget.
        let peer = if self.host == "localhost" && path.starts_with("/pl/") {
            2
        } else {
            1
        };
        browser_request(path, self.host)
            .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, peer], 1234))))
    }

    async fn get(&self, path: &str) -> TestResult<Response> {
        self.get_with_cookie(path, "").await
    }

    async fn get_with_cookie(&self, path: &str, cookie: &str) -> TestResult<Response> {
        Ok(self
            .app
            .clone()
            .oneshot(
                self.request(path)
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())?,
            )
            .await?)
    }

    async fn submit(
        &self,
        path: &str,
        cookie: &str,
        csrf: &str,
        origin: &str,
        fields: &[(&str, &str)],
    ) -> TestResult<Response> {
        let mut fields = fields.to_vec();
        fields.push(("_csrf", csrf));
        Ok(self
            .app
            .clone()
            .oneshot(
                self.request(path)
                    .method(Method::POST)
                    .header(header::COOKIE, cookie)
                    .header(header::ORIGIN, origin)
                    .header("sec-fetch-site", "same-origin")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(serde_urlencoded::to_string(fields)?))?,
            )
            .await?)
    }

    async fn checked_submit(
        &self,
        path: &str,
        cookie: &str,
        csrf: &str,
        fields: &[(&str, &str)],
    ) -> TestResult<Response> {
        let wrong_origin = if self.origin == "http://localhost" {
            "https://localhost"
        } else {
            "https://other.example.test"
        };
        for (origin, token) in [(wrong_origin, csrf), (self.origin, "invalid")] {
            let refusal = self.submit(path, cookie, token, origin, fields).await?;
            assert_eq!(
                refusal.status(),
                StatusCode::FORBIDDEN,
                "{path} with {origin}"
            );
        }
        self.submit(path, cookie, csrf, self.origin, fields).await
    }

    async fn submit_form(
        &self,
        get_path: &str,
        post_path: &str,
        fields: &[(&str, &str)],
    ) -> TestResult<(Response, String, String)> {
        let (cookie, csrf, html) = form_page(self.get(get_path).await?).await?;
        assert!(html.contains(&format!("action=\"{post_path}\"")));
        let response = self
            .checked_submit(post_path, &cookie, &csrf, fields)
            .await?;
        assert_eq!(response.status(), StatusCode::FOUND, "{post_path}");
        Ok((response, cookie, csrf))
    }
}

async fn exercise_forms(
    browser: &Browser<'_>,
    pool: &PgPool,
    lang: &str,
    mfa_enabled: bool,
) -> TestResult {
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
    let (response, cookie, csrf) = browser.submit_form(&login, &login, &fields).await?;
    assert_eq!(response.headers()[header::LOCATION], format!("/{lang}/"));
    assert_ne!(session_cookie(&response)?, cookie);
    let replay = browser
        .submit(&login, &cookie, &csrf, browser.origin, &fields)
        .await?;
    assert_eq!(replay.status(), StatusCode::FORBIDDEN);
    let sessions: i64 = sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id=$1")
        .bind(account)
        .fetch_one(pool)
        .await?;
    assert_eq!(sessions, 1);

    if browser.host == "localhost" {
        exercise_sudo_and_logout(browser, pool, lang, account, &response).await?;
    }

    let forgot = format!("/{lang}/forgot-password");
    let (response, _, _) = browser
        .submit_form(&forgot, &forgot, &[("email", &email)])
        .await?;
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
    let (response, _, _) = browser.submit_form(&link, &reset, &fields).await?;
    assert_eq!(response.headers()[header::LOCATION], login);
    let consumed: bool = sqlx::query_scalar(
        "SELECT used_at IS NOT NULL FROM account_password_resets WHERE account_id=$1",
    )
    .bind(account)
    .fetch_one(pool)
    .await?;
    assert!(consumed);
    let (cookie, csrf, _) = form_page(browser.get(&reset).await?).await?;
    let replay = browser
        .submit(&reset, &cookie, &csrf, browser.origin, &fields)
        .await?;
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
    let (response, _, _) = browser.submit_form(&recover, &recover, &fields).await?;
    assert_eq!(response.headers()[header::LOCATION], login);
    let (cookie, csrf, _) = form_page(browser.get(&recover).await?).await?;
    let replay = browser
        .submit(&recover, &cookie, &csrf, browser.origin, &fields)
        .await?;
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
    if mfa_enabled {
        exercise_mfa(browser, pool, lang, account, &email).await?;
    }
    Ok(())
}

async fn exercise_sudo_and_logout(
    browser: &Browser<'_>,
    pool: &PgPool,
    lang: &str,
    account: AccountId,
    login: &Response,
) -> TestResult {
    let cookie = session_cookie(login)?;
    let sudo = format!("/{lang}/account/sudo");
    let page = browser.get_with_cookie(&sudo, &cookie).await?;
    assert_eq!(page.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(page.into_body(), 128 * 1024).await?.to_vec())?;
    let csrf = csrf_token(&html)?;
    let response = browser
        .checked_submit(&sudo, &cookie, csrf, &[("current_password", CURRENT)])
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND, "{sudo}");
    let rotated = session_cookie(&response)?;
    assert_ne!(rotated, cookie);
    let (sudo_active, token): (bool, String) = sqlx::query_as(
        "SELECT sudo_until > now(), csrf_token FROM web_sessions WHERE account_id=$1",
    )
    .bind(account)
    .fetch_one(pool)
    .await?;
    assert!(sudo_active);
    let logout = format!("/{lang}/logout");
    let response = browser
        .checked_submit(&logout, &rotated, &token, &[])
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND, "{logout}");
    assert_eq!(response.headers()[header::LOCATION], format!("/{lang}/"));
    let sessions: i64 = sqlx::query_scalar("SELECT count(*) FROM web_sessions WHERE account_id=$1")
        .bind(account)
        .fetch_one(pool)
        .await?;
    assert_eq!(sessions, 0);
    let replay = browser
        .submit(&logout, &rotated, &token, browser.origin, &[])
        .await?;
    assert_eq!(replay.status(), StatusCode::FORBIDDEN);
    Ok(())
}

async fn exercise_mfa(
    browser: &Browser<'_>,
    pool: &PgPool,
    lang: &str,
    account: AccountId,
    email: &str,
) -> TestResult {
    let mfa = Mfa::new(pool.clone(), [7; 32]);
    let enrollment = mfa
        .enroll(account, RECOVERED)
        .await?
        .ok_or("MFA enrollment")?;
    let secret = totp_rs::Secret::Encoded(enrollment.secret).to_bytes()?;
    let totp = totp_rs::TOTP::new(totp_rs::Algorithm::SHA1, 6, 1, 30, secret)?;
    let code = totp.generate(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs());
    let codes = mfa
        .confirm(account, RECOVERED, &code)
        .await?
        .ok_or("MFA confirmation")?;
    let recovery = codes.first().ok_or("MFA recovery code")?;

    let login = format!("/{lang}/login");
    let challenge = format!("/{lang}/mfa/challenge");
    let (response, _, _) = browser
        .submit_form(&login, &login, &[("email", email), ("password", RECOVERED)])
        .await?;
    assert_eq!(response.headers()[header::LOCATION], challenge);
    let pending = session_cookie(&response)?;
    let page = browser.get_with_cookie(&challenge, &pending).await?;
    assert_eq!(page.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(page.into_body(), 128 * 1024).await?.to_vec())?;
    let csrf = csrf_token(&html)?;
    let email_path = format!("/{lang}/mfa/email");
    assert!(html.contains(&format!("action=\"{email_path}\"")));
    let response = browser
        .checked_submit(&email_path, &pending, csrf, &[])
        .await?;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let email_tokens: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM account_mfa_tokens WHERE account_id=$1 AND purpose='email'",
    )
    .bind(account)
    .fetch_one(pool)
    .await?;
    assert_eq!(email_tokens, 0);

    let fields = [("code", recovery.as_str()), ("remember", "yes")];
    let response = browser
        .checked_submit(&challenge, &pending, csrf, &fields)
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(response.headers()[header::LOCATION], format!("/{lang}/"));
    let authenticated = session_cookie(&response)?;
    assert_ne!(authenticated, pending);
    let grant: String =
        sqlx::query_scalar("SELECT data->>'mfa_grant' FROM web_sessions WHERE account_id=$1")
            .bind(account)
            .fetch_one(pool)
            .await?;
    assert!(mfa.satisfied(account, &grant).await?);
    let replay = browser
        .submit(&challenge, &pending, csrf, browser.origin, &fields)
        .await?;
    assert_eq!(replay.status(), StatusCode::FORBIDDEN);

    let settings = format!("/{lang}/mfa");
    let devices = format!("{settings}/devices");
    let page = browser.get_with_cookie(&settings, &authenticated).await?;
    assert_eq!(page.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(page.into_body(), 128 * 1024).await?.to_vec())?;
    let csrf = csrf_token(&html)?;
    let device = mfa
        .devices(account)
        .await?
        .pop()
        .ok_or("remembered device")?;
    assert!(html.contains(&format!("action=\"{devices}\"")));
    assert!(html.contains(&format!("value=\"{device}\"")));
    let response = browser
        .checked_submit(&devices, &authenticated, csrf, &[("device", &device)])
        .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        response.headers()[header::LOCATION],
        format!("{settings}#remembered-devices")
    );
    assert!(mfa.devices(account).await?.is_empty());
    let rotated = session_cookie(&response)?;
    let page = browser.get_with_cookie(&settings, &rotated).await?;
    assert_eq!(page.status(), StatusCode::OK);
    let html = to_bytes(page.into_body(), 128 * 1024).await?;
    assert!(!std::str::from_utf8(&html)?.contains(&format!("action=\"{devices}\"")));

    let mut keys = RecoveryKeys::new(pool.clone());
    keys.enabled = Enabled(true);
    let key = keys.generate(account, RECOVERED).await?;
    keys.confirm(account, RECOVERED, &key).await?;
    let disable = format!("/{lang}/mfa/disable");
    let fields = [("email", email), ("recovery_key", key.as_str())];
    let (response, cookie, csrf) = browser.submit_form(&disable, &disable, &fields).await?;
    assert_eq!(response.headers()[header::LOCATION], login);
    assert!(!mfa.enrolled(account).await?);
    let used: bool = sqlx::query_scalar(
        "SELECT used_at IS NOT NULL FROM account_recovery_keys WHERE account_id=$1",
    )
    .bind(account)
    .fetch_one(pool)
    .await?;
    assert!(used);
    let replay = browser
        .submit(&disable, &cookie, &csrf, browser.origin, &fields)
        .await?;
    assert_eq!(replay.headers()[header::LOCATION], disable);
    Ok(())
}
