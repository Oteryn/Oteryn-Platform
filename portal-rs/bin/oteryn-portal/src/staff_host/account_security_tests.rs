use super::*;
use oteryn_support::sanctions::enforcement::Profiles;
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[tokio::test]
async fn postgres_staff_host_account_security_forms() -> TestResult {
    const MODE: &str = "STAFF_HOST_ACCOUNT_SECURITY_TEST_MODE";
    let Ok(mode) = std::env::var(MODE) else {
        for (mode, credentials, native) in [
            ("enabled", "true", "true"),
            ("native-disabled", "true", "false"),
            ("disabled", "false", "false"),
        ] {
            let result = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "staff_host::tests::account_security_tests::postgres_staff_host_account_security_forms",
                    "--exact",
                    "--nocapture",
                ])
                .env(MODE, mode)
                .env("OTERYN_ENV", "testing")
                .env("APP_ENV", "testing")
                .env("OTERYN_ADMIN_PANEL", "true")
                .env("OTERYN_ADMIN_HOST", STAFF)
                .env("OTERYN_PUBLIC_ORIGIN", format!("https://{PUBLIC}"))
                .env("OTERYN_ACCOUNT_LOGIN", "true")
                .env("OTERYN_ACCOUNT_MFA", "true")
                .env("OTERYN_MFA_KEY", "07".repeat(32))
                .env("OTERYN_ACCOUNT_CREDENTIALS", credentials)
                .env("OTERYN_PANEL_NATIVE_DEVICES_ENABLED", native)
                .env("OTERYN_NATIVE_REMEMBERED_DEVICES_ENABLED", native)
                .env("OTERYN_ADMIN_CONSOLE", credentials)
                .env("PORTAL_GAME_ENFORCEMENT_ENABLED", credentials)
                .env("OTERYN_NOTIFY_UNSUBSCRIBE_KEY", "u".repeat(32))
                .env("OTERYN_NOTIFY_UNSUBSCRIBE_URL", format!("https://{PUBLIC}/unsubscribe"))
                .status()?;
            assert!(result.success(), "{mode}");
        }
        return Ok(());
    };
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let (account, codes) = seed_operator(pool).await?;
    let foreign: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES('other@example.test','unused','active','en',now()) RETURNING id",
    )
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id)
         SELECT $1,id FROM roles WHERE key IN ('platform_admin','game_master_senior')",
    )
    .bind(account)
    .execute(pool)
    .await?;
    let review: Uuid = sqlx::query_scalar(
        "WITH w AS (INSERT INTO world_status(id,name) VALUES(uuidv7(),'Review world') RETURNING id),
              t AS (INSERT INTO admin_sanction_review_targets(world_id,account_id,character_id)
                    SELECT id,$1,uuidv7() FROM w RETURNING id),
              g AS (INSERT INTO admin_sanction_review_grants(staff_id,target_id)
                    SELECT $2,id FROM t RETURNING target_id),
              r AS (INSERT INTO player_reports(reporter_account_id,request_key,report_type,category,target_reference)
                    VALUES($1,uuidv7(),'player','conduct',$1::uuid::text) RETURNING id)
         INSERT INTO admin_sanction_reviews(target_id,report_id,kind,reason,requested_by)
         SELECT g.target_id,r.id,'ban','conduct',$2 FROM g CROSS JOIN r RETURNING id",
    )
    .bind(foreign)
    .bind(account)
    .fetch_one(pool)
    .await?;
    let foreign_family = legacy_device(pool, foreign).await?;
    let app = browser_app(pool)?;
    for (locale, code) in ["en", "pl"].into_iter().zip(&codes) {
        let cookie = finish_mfa(&app, STAFF, "/en/login", code, "/admin").await?;
        let family = legacy_device(pool, account).await?;
        let browser = Browser { locale, cookie };
        if mode == "enabled" {
            verify_confirm_and_revoke(&app, pool, browser, account, family, foreign_family, review)
                .await?;
        } else {
            verify_disabled(&app, &browser, family, mode == "native-disabled").await?;
            assert!(!revoked(pool, family).await?);
        }
    }
    assert!(!revoked(pool, foreign_family).await?);
    db.close().await
}

fn browser_app(pool: &PgPool) -> TestResult<Router> {
    let app = public_routes(pool.clone())
        .merge(crate::login_http::configured_router(pool.clone()))
        .merge(crate::credentials_http::configured_router(pool.clone()))
        .merge(oteryn_admin::console::access::configured_router(
            pool.clone(),
        )?)
        .merge(
            oteryn_support::tickets::configured_support_router_with_enforcement(
                pool.clone(),
                &format!("https://{PUBLIC}"),
                Profiles::parse(Some(r#"["MUTE"]"#))?,
            )?,
        );
    let app = crate::mfa_http::configured(app, pool.clone(), None)?;
    let app = app.layer(middleware::from_fn_with_state(
        Shell {
            registry: oteryn_ui::Registry::default(),
            sessions: SessionLayer::new(pool.clone()),
        },
        shell,
    ));
    configured(oteryn_web::secure_public(oteryn_web::register::configured(
        app,
    )))
}

async fn legacy_device(pool: &PgPool, account: Uuid) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    // Use a remembered row in the pre-key device format.
    sqlx::query(
        "INSERT INTO device_sessions(id,account_id,client_id,enrollment_token_id,
          game_generation,native_generation,absolute_expires_at,idle_expires_at,created_at)
         VALUES($1,$2,uuidv7(),$3,1,1,9999999999,9999999999,now()-interval '1 day')",
    )
    .bind(id)
    .bind(account)
    .bind(id.to_string())
    .execute(pool)
    .await?;
    Ok(id)
}

async fn revoked(pool: &PgPool, id: Uuid) -> TestResult<bool> {
    Ok(
        sqlx::query_scalar("SELECT revoked_at IS NOT NULL FROM device_sessions WHERE id=$1")
            .bind(id)
            .fetch_one(pool)
            .await?,
    )
}

struct Browser {
    locale: &'static str,
    cookie: String,
}

impl Browser {
    fn request(&self, path: &str) -> TestResult<Builder> {
        let peer = if self.locale == "en" { 1 } else { 2 };
        let mut request = browser_request(path, STAFF)
            .header(header::COOKIE, &self.cookie)
            .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, peer], 1234))));
        request
            .headers_mut()
            .ok_or("invalid browser request")?
            .insert(
                header::ACCEPT_LANGUAGE,
                header::HeaderValue::from_static(self.locale),
            );
        Ok(request)
    }

    async fn get(&self, app: &Router, path: &str) -> TestResult<Response> {
        Ok(app
            .clone()
            .oneshot(self.request(path)?.body(Body::empty())?)
            .await?)
    }

    async fn html(&self, app: &Router, path: &str) -> TestResult<String> {
        let response = self.get(app, path).await?;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        Ok(String::from_utf8(
            to_bytes(response.into_body(), 128 * 1024).await?.to_vec(),
        )?)
    }

    async fn post(
        &self,
        app: &Router,
        path: &str,
        csrf: &str,
        field: (&str, &str),
    ) -> TestResult<Response> {
        let request = self
            .request(path)?
            .method(Method::POST)
            .header(header::ORIGIN, format!("https://{STAFF}"))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(serde_urlencoded::to_string([
                ("_csrf", csrf),
                field,
            ])?))?;
        Ok(app.clone().oneshot(request).await?)
    }
}

async fn verify_disabled(
    app: &Router,
    browser: &Browser,
    family: Uuid,
    credentials_enabled: bool,
) -> TestResult {
    let lang = browser.locale;
    let mfa = browser.html(app, &format!("/{lang}/mfa")).await?;
    let moderation = browser
        .html(app, "/admin/moderation/enforcement/create")
        .await?;
    let sudo = format!("/{lang}/account/sudo");
    let revoke = format!("/{lang}/mfa/native-devices");
    assert!(!mfa.contains(&sudo));
    assert!(!mfa.contains(&revoke));
    assert_eq!(moderation.contains(&sudo), credentials_enabled);
    let status = if credentials_enabled {
        StatusCode::OK
    } else {
        StatusCode::NOT_FOUND
    };
    assert_eq!(browser.get(app, &sudo).await?.status(), status);
    assert_eq!(
        browser
            .get(app, &format!("/admin/console/sanctions?lang={lang}"))
            .await?
            .status(),
        status
    );
    assert_eq!(
        browser
            .post(
                app,
                &revoke,
                csrf_token(&mfa)?,
                ("family", &family.to_string())
            )
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    Ok(())
}

async fn verify_confirm_and_revoke(
    app: &Router,
    pool: &PgPool,
    mut browser: Browser,
    account: Uuid,
    family: Uuid,
    foreign_family: Uuid,
    review_id: Uuid,
) -> TestResult {
    let lang = browser.locale;
    let reviews = format!("/admin/console/sanctions?lang={lang}");
    let review_detail = format!("{reviews}&id={review_id}");
    let moderation = "/admin/moderation/enforcement/create";
    let mfa = format!("/{lang}/mfa");
    let sudo = format!("/{lang}/account/sudo");
    let revoke = format!("/{lang}/mfa/native-devices");
    let family_value = family.to_string();
    let family_field = ("family", family_value.as_str());

    let mut confirmation = String::new();
    for caller in [&reviews, &review_detail, moderation, &mfa] {
        let page = browser.html(app, caller).await?;
        assert!(page.contains(&format!(r#"href="{sudo}""#)), "{caller}");
        confirmation = browser.html(app, &sudo).await?;
    }
    assert!(confirmation.contains(&format!(r#"<html lang="{lang}""#)));
    assert!(confirmation.contains(r#"name="current_password""#));
    let settings = browser.html(app, &mfa).await?;
    assert!(settings.contains(&format!(r#"action="{revoke}""#)));
    assert!(settings.contains(&format!(r#"name="family" value="{family}""#)));
    assert!(!settings.contains(&foreign_family.to_string()));
    assert_eq!(
        browser
            .post(app, &revoke, csrf_token(&settings)?, family_field)
            .await?
            .status(),
        StatusCode::FORBIDDEN,
        "revocation requires recent confirmation"
    );

    let csrf = csrf_token(&confirmation)?;
    let password = ("current_password", "test password");
    assert_eq!(
        browser
            .post(app, &sudo, "invalid", password)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    let wrong = browser
        .post(app, &sudo, csrf, ("current_password", "wrong password"))
        .await?;
    assert_eq!(wrong.status(), StatusCode::FOUND);
    assert_eq!(wrong.headers()[header::LOCATION], sudo);
    assert_eq!(sudo_owner(pool, &browser.cookie).await?, None);
    assert!(!revoked(pool, family).await?);

    let confirmed = browser.post(app, &sudo, csrf, password).await?;
    assert_eq!(confirmed.status(), StatusCode::FOUND);
    let old_cookie = std::mem::replace(&mut browser.cookie, session_cookie(&confirmed)?);
    assert_ne!(old_cookie, browser.cookie);
    assert_eq!(sudo_owner(pool, &old_cookie).await?, None);
    assert_eq!(sudo_owner(pool, &browser.cookie).await?, Some(account));
    let review = browser.html(app, &reviews).await?;
    assert!(review.contains(r#"action="/admin/console/sanctions""#));
    assert!(!review.contains(&format!(r#"href="{sudo}""#)));
    let detail = browser.html(app, &review_detail).await?;
    assert!(!detail.contains(&format!(r#"href="{sudo}""#)));

    let settings = browser.html(app, &mfa).await?;
    let csrf = csrf_token(&settings)?;
    assert_eq!(
        browser
            .post(app, &revoke, "invalid", family_field)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        browser
            .post(app, &revoke, csrf, ("family", &foreign_family.to_string()))
            .await?
            .status(),
        StatusCode::FORBIDDEN,
        "revocation is owner-scoped"
    );
    assert!(!revoked(pool, family).await?);
    let response = browser.post(app, &revoke, csrf, family_field).await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(response.headers()[header::LOCATION], mfa);
    let old_cookie = std::mem::replace(&mut browser.cookie, session_cookie(&response)?);
    assert_ne!(old_cookie, browser.cookie);
    assert!(revoked(pool, family).await?);

    let app = browser_app(pool)?;
    let settings = browser.html(&app, &mfa).await?;
    assert!(!settings.contains(&family_value));
    assert_eq!(
        browser
            .post(&app, &revoke, csrf_token(&settings)?, family_field)
            .await?
            .status(),
        StatusCode::FORBIDDEN,
        "a replay with the current session still cannot revoke a revoked family"
    );
    let audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE actor=$1 AND action='account.native_device.revoked' AND target=$2",
    )
    .bind(account)
    .bind(family_value)
    .fetch_one(pool)
    .await?;
    assert_eq!(audits, 1);

    let (devices, _) = oteryn_identity::native_devices::list(pool, account, None).await?;
    assert!(
        devices
            .iter()
            .any(|device| device.id == family && !device.can_revoke())
    );
    let (_, token) = browser.cookie.split_once('=').ok_or("invalid cookie")?;
    let export = oteryn_identity::export::stream_download(
        pool,
        &oteryn_identity::export::ExportConfig { enabled: true },
        token,
    )
    .await
    .map_err(|status| format!("owner export: {status}"))?;
    let export: serde_json::Value = serde_json::from_slice(&to_bytes(export, 128 * 1024).await?)?;
    assert!(
        export["device_sessions"]
            .as_array()
            .ok_or("missing device export")?
            .iter()
            .any(|row| row["id"] == family.to_string() && row["revoked_at"].is_i64())
    );
    assert!(
        export["credential_security_events"]
            .as_array()
            .ok_or("missing credential events")?
            .iter()
            .any(|row| row["kind"] == "sudo_confirmed")
    );
    Ok(())
}

async fn sudo_owner(pool: &PgPool, cookie: &str) -> TestResult<Option<Uuid>> {
    let (_, token) = cookie.split_once('=').ok_or("invalid cookie")?;
    let hash = Sha256::digest(token.as_bytes());
    Ok(oteryn_identity::credentials::sudo_account(pool, &hash).await?)
}
