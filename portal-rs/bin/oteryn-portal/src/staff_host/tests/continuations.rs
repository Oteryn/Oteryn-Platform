use super::*;
use oteryn_identity::abuse::turnstile::Verifier;
use uuid::Uuid;

const HOST: &str = "localhost:18443";
const CALLBACK: &str = "http://127.0.0.1:43210/callback";

fn run_with_flags(name: &str, enabled: &str, flags: &[(&str, &str)]) -> TestResult<bool> {
    let child = "OTERYN_STAFF_CONTINUATION_TEST";
    if std::env::var_os(child).is_some() {
        return Ok(true);
    }
    let status = std::process::Command::new(std::env::current_exe()?)
        .args([name, "--exact", "--nocapture"])
        .env(child, enabled)
        .env("OTERYN_ENV", "testing")
        .env("OTERYN_ADMIN_PANEL", "true")
        .env("OTERYN_ADMIN_HOST", HOST)
        .env("OTERYN_PUBLIC_ORIGIN", format!("https://{HOST}"))
        .env("OTERYN_ACCOUNT_LOGIN", "true")
        .env("OTERYN_ACCOUNT_MFA", "true")
        .env("OTERYN_ACCOUNT_CREDENTIALS", "true")
        .env("OTERYN_ACCOUNT_PASSKEYS", "false")
        .env("OTERYN_TURNSTILE_ENABLED", "false")
        .env("OTERYN_MFA_KEY", "07".repeat(32))
        .env("PORTAL_COIN_PURCHASES_ENABLED", "false")
        .env("PORTAL_OAUTH_CONFIG", r#"{"enabled":false}"#)
        .envs(flags.iter().copied())
        .status()?;
    assert!(status.success(), "{name} with flag {enabled}");
    Ok(false)
}

async fn get(app: &Router, path: &str, locale: &str, cookie: &str) -> TestResult<Response> {
    Ok(app
        .clone()
        .oneshot(
            browser_request_with_language(path, HOST, locale)
                .header(header::COOKIE, cookie)
                .body(Body::empty())?,
        )
        .await?)
}

async fn post(
    app: &Router,
    path: &str,
    locale: &str,
    cookie: &str,
    fields: &[(&str, &str)],
) -> TestResult<Response> {
    Ok(app
        .clone()
        .oneshot(
            browser_request_with_language(path, HOST, locale)
                .method(Method::POST)
                .header(header::COOKIE, cookie)
                .header(header::ORIGIN, format!("https://{HOST}"))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(serde_urlencoded::to_string(fields)?))?,
        )
        .await?)
}

fn location(response: &Response) -> TestResult<&str> {
    Ok(response.headers()[header::LOCATION].to_str()?)
}

async fn html(response: Response) -> TestResult<String> {
    assert_eq!(response.status(), StatusCode::OK);
    Ok(String::from_utf8(
        to_bytes(response.into_body(), 256 * 1024).await?.to_vec(),
    )?)
}

async fn password(
    app: &Router,
    path: &str,
    locale: &str,
    cookie: &str,
    csrf: &str,
    password: &str,
) -> TestResult<Response> {
    post(
        app,
        path,
        locale,
        cookie,
        &[
            ("_csrf", csrf),
            ("email", "operator@example.test"),
            ("password", password),
        ],
    )
    .await
}

async fn complete(
    app: &Router,
    path: &str,
    locale: &str,
    pending: &str,
    code: &str,
) -> TestResult<Response> {
    let page = html(get(app, path, locale, pending).await?).await?;
    post(
        app,
        path,
        locale,
        pending,
        &[("_csrf", csrf_token(&page)?), ("code", code)],
    )
    .await
}

async fn confirmation_login(app: &Router, target: &str, locale: &str) -> TestResult<String> {
    let guard = get(app, target, locale, "").await?;
    assert_eq!(guard.status(), StatusCode::SEE_OTHER);
    Ok(location(&guard)?.to_owned())
}

async fn abandoned_staff_login(app: &Router, pool: &PgPool, locale: &str) -> TestResult<String> {
    let target = format!("/{locale}/admin/roles/confirm");
    let login = confirmation_login(app, &target, locale).await?;
    let (cookie, _, _) = form_page(get(app, &login, locale, "").await?).await?;
    if locale == "en" {
        // Model a browser session persisted by the previous portal version.
        store_legacy_staff_return(pool, &cookie, &target).await?;
    }
    Ok(cookie)
}

async fn store_legacy_staff_return(pool: &PgPool, cookie: &str, target: &str) -> TestResult {
    sqlx::query("UPDATE web_sessions SET data=jsonb_set(data, '{identity.staff_return}', to_jsonb($2::text)) WHERE id_hash=$1")
        .bind(cookie_hash(cookie)?.as_slice()).bind(target).execute(pool).await?;
    Ok(())
}

async fn resume_public_login(
    app: &Router,
    restarted: &Router,
    pool: &PgPool,
    target: &str,
    locale: &str,
    cookie: &str,
    code: &str,
) -> TestResult<String> {
    let redirect = get(app, target, locale, cookie).await?;
    assert_eq!(redirect.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&redirect)?, format!("/{locale}/login"));
    let page = html(get(app, location(&redirect)?, locale, cookie).await?).await?;
    let response = password(
        app,
        login_action(&page)?,
        locale,
        cookie,
        csrf_token(&page)?,
        "test password",
    )
    .await?;
    assert_eq!(response.status(), StatusCode::FOUND);
    let pending = session_cookie(&response)?;
    if locale == "en" {
        // Older pending MFA rows may already contain both public and staff returns.
        store_legacy_staff_return(pool, &pending, "/en/admin/roles/confirm").await?;
    }
    let authenticated = complete(restarted, location(&response)?, locale, &pending, code).await?;
    assert_eq!(authenticated.status(), StatusCode::FOUND);
    assert_eq!(location(&authenticated)?, target);
    let cookie = session_cookie(&authenticated)?;
    assert_eq!(
        get(restarted, target, locale, &cookie).await?.status(),
        StatusCode::OK
    );
    assert_eq!(
        get(restarted, target, locale, &cookie).await?.status(),
        StatusCode::OK
    );
    Ok(cookie)
}

#[tokio::test]
async fn postgres_oauth_login_does_not_resume_abandoned_staff_confirmation() -> TestResult {
    let name = concat!(
        "staff_host::tests::continuations",
        "::postgres_oauth_login_does_not_resume_abandoned_staff_confirmation"
    );
    let mut child = false;
    for enabled in ["true", "false"] {
        let config = serde_json::json!({
            "enabled": enabled == "true",
            "clients": [{"client_id":"native-test","redirect_uris":[CALLBACK]}]
        })
        .to_string();
        if run_with_flags(name, enabled, &[("PORTAL_OAUTH_CONFIG", &config)])? {
            child = true;
            break;
        }
    }
    if !child {
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let (account, codes) = seed_staff(&db.pool).await?;
    let app = shared_host_router(&db.pool)?;
    let restarted = shared_host_router(&db.pool)?;
    let target = format!(
        "/oauth/authorize?{}",
        serde_urlencoded::to_string([
            ("response_type", "code"),
            ("client_id", "native-test"),
            ("redirect_uri", CALLBACK),
            ("scope", "game:ticket"),
            ("state", "test-oauth-state"),
            (
                "code_challenge",
                "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
            ),
            ("code_challenge_method", "S256"),
        ])?
    );
    for (locale, code) in ["pl", "en"].into_iter().zip(&codes) {
        let cookie = abandoned_staff_login(&app, &db.pool, locale).await?;
        if oteryn_gameauth::oauth::Config::from_env().enabled {
            let authenticated =
                resume_public_login(&app, &restarted, &db.pool, &target, locale, &cookie, code)
                    .await?;
            let page = html(get(&app, &target, locale, &authenticated).await?).await?;
            let fields = serde_urlencoded::from_str::<Vec<(String, String)>>(
                target.split_once('?').ok_or("OAuth query")?.1,
            )?;
            let mut fields: Vec<_> = fields
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str()))
                .collect();
            fields.push(("decision", "approve"));
            fields.push(("_csrf", "invalid"));
            let refused = post(&app, "/oauth/authorize", locale, &authenticated, &fields).await?;
            assert!(refused.status().is_client_error());
            fields.pop();
            fields.push(("_csrf", csrf_token(&page)?));
            let approved = post(&app, "/oauth/authorize", locale, &authenticated, &fields).await?;
            assert!(
                approved.status().is_redirection(),
                "OAuth approval: {}",
                approved.status()
            );
            assert!(location(&approved)?.starts_with(&format!("{CALLBACK}?code=")));
        } else {
            assert!(
                !get(&app, &target, locale, &cookie)
                    .await?
                    .status()
                    .is_redirection()
            );
        }
    }
    if oteryn_gameauth::oauth::Config::from_env().enabled {
        // The browser can also abandon OAuth and explicitly choose staff confirmation.
        let oauth = get(&app, &target, "en", "").await?;
        let cookie = session_cookie(&oauth)?;
        let confirmation = "/en/admin/roles/confirm";
        let sign_in = confirmation_login(&app, confirmation, "en").await?;
        let page = html(get(&app, &sign_in, "en", &cookie).await?).await?;
        let challenge = password(
            &app,
            login_action(&page)?,
            "en",
            &cookie,
            csrf_token(&page)?,
            "test password",
        )
        .await?;
        let completed = complete(
            &restarted,
            location(&challenge)?,
            "en",
            &session_cookie(&challenge)?,
            &codes[2],
        )
        .await?;
        assert_eq!(location(&completed)?, confirmation);
        assert_eq!(
            get(&restarted, confirmation, "en", &session_cookie(&completed)?)
                .await?
                .status(),
            StatusCode::OK
        );
    }
    let codes: i64 =
        sqlx::query_scalar("SELECT count(*) FROM oauth_authorization_codes WHERE account_id=$1")
            .bind(account)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(
        codes,
        if oteryn_gameauth::oauth::Config::from_env().enabled {
            2
        } else {
            0
        }
    );
    db.close().await
}

#[tokio::test]
async fn postgres_coin_checkout_login_does_not_resume_abandoned_staff_confirmation() -> TestResult {
    let name = concat!(
        "staff_host::tests::continuations",
        "::postgres_coin_checkout_login_does_not_resume_abandoned_staff_confirmation"
    );
    if !run_with_flags(name, "true", &[("PORTAL_COIN_PURCHASES_ENABLED", "true")])? {
        run_with_flags(name, "false", &[])?;
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let (account, codes) = seed_staff(&db.pool).await?;
    let app = shared_host_router(&db.pool)?;
    let restarted = shared_host_router(&db.pool)?;
    let order = Uuid::now_v7();
    let target = oteryn_payments::coin::checkout_path(order);
    // A persisted terminal order has a readable checkout without triggering payment.
    let quote = Uuid::now_v7();
    let package = Uuid::now_v7();
    sqlx::query("INSERT INTO coin_purchase_quotes(id,payer_account_id,package_id,coins,minor_units,currency,exponent,environment,expires_at) VALUES($1,$2,$3,10,100,'PLN',2,'testing',now())")
        .bind(quote).bind(account).bind(package).execute(&db.pool).await?;
    sqlx::query("INSERT INTO coin_purchase_orders(id,payer_account_id,request_id,quote_id,package_id,coins,minor_units,currency,exponent,environment,payment_intent_id,state,code) VALUES($1,$2,$3,$4,$5,10,100,'PLN',2,'testing',$6,'failed','PAYMENT_FAILED')")
        .bind(order).bind(account).bind(Uuid::now_v7()).bind(quote).bind(package).bind(Uuid::now_v7()).execute(&db.pool).await?;
    let cookie = abandoned_staff_login(&app, &db.pool, "pl").await?;
    if std::env::var("PORTAL_COIN_PURCHASES_ENABLED").as_deref() == Ok("true") {
        let authenticated = resume_public_login(
            &app, &restarted, &db.pool, &target, "pl", &cookie, &codes[0],
        )
        .await?;
        let unknown = oteryn_payments::coin::checkout_path(Uuid::now_v7());
        assert_eq!(
            get(&app, &unknown, "en", &authenticated).await?.status(),
            StatusCode::NOT_FOUND
        );
        let other: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at) VALUES('other@example.test',$1,'active','en',now()) RETURNING id",
        ).bind(oteryn_identity::password::hash("test password")?).fetch_one(&db.pool).await?;
        assert_ne!(other, account);
        let (cookie, csrf, _) = form_page(get(&app, "/en/login", "en", "").await?).await?;
        let result = post(
            &app,
            "/en/login",
            "en",
            &cookie,
            &[
                ("_csrf", &csrf),
                ("email", "other@example.test"),
                ("password", "test password"),
            ],
        )
        .await?;
        assert_eq!(
            get(&app, &target, "en", &session_cookie(&result)?)
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
    } else {
        assert_eq!(
            get(&app, &target, "pl", &cookie).await?.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
    let state: (String, i64) =
        sqlx::query_as("SELECT state,revision FROM coin_purchase_orders WHERE id=$1")
            .bind(order)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(state, ("failed".into(), 1));
    db.close().await
}

#[tokio::test]
async fn postgres_confirmation_login_resumes_after_another_tab_signs_in() -> TestResult {
    let name = "staff_host::tests::continuations::postgres_confirmation_login_resumes_after_another_tab_signs_in";
    if !run_with_flags(name, "true", &[])? {
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let (account, codes) = seed_staff(&db.pool).await?;
    let app = shared_host_router(&db.pool)?;
    let restarted = shared_host_router(&db.pool)?;
    for (locale, code) in ["en", "pl"].into_iter().zip(codes) {
        let target = format!("/{locale}/admin/roles/confirm?view=active");
        let login = confirmation_login(&app, &target, locale).await?;
        let cookie = finish_mfa(
            (&app, &restarted),
            HOST,
            &format!("/{locale}/login"),
            locale,
            &code,
            &format!("/{locale}/"),
        )
        .await?;
        let response = get(&restarted, &login, locale, &cookie).await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(location(&response)?, target);
        let page = html(get(&restarted, &target, locale, &cookie).await?).await?;
        let response = password(&app, &login, locale, &cookie, "invalid", "test password").await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let response = password(
            &app,
            &login,
            locale,
            &cookie,
            csrf_token(&page)?,
            "test password",
        )
        .await?;
        assert_eq!(location(&response)?, target);
        assert!(response.headers().get(header::SET_COOKIE).is_none());
        assert_eq!(
            get(
                &app,
                "/login?next=%2F%2Foutside.example.test",
                locale,
                &cookie
            )
            .await?
            .status(),
            StatusCode::OK
        );
        if locale == "pl" {
            sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
                .bind(account)
                .execute(&db.pool)
                .await?;
            assert_eq!(
                get(&app, &target, locale, &cookie).await?.status(),
                StatusCode::FORBIDDEN
            );
        }
    }
    db.close().await
}

#[tokio::test]
async fn postgres_turnstile_alias_preserves_validated_confirmation_through_rejection() -> TestResult
{
    let name = "staff_host::tests::continuations::postgres_turnstile_alias_preserves_validated_confirmation_through_rejection";
    if !run_with_flags(name, "true", &[])? {
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let (_, codes) = seed_staff(&db.pool).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}/siteverify", listener.local_addr()?);
    let stub = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().route(
                "/siteverify",
                axum::routing::post(|| async {
                    axum::Json(serde_json::json!({"success": true, "hostname": "localhost"}))
                }),
            ),
        )
        .await
    });
    let verifier = Verifier::from_lookup(|key| match key {
        "OTERYN_TURNSTILE_ENABLED" => Some("true".into()),
        "OTERYN_TURNSTILE_SITE_KEY" => Some("fixture-site-key".into()),
        "OTERYN_TURNSTILE_SECRET_KEY" => Some("fixture-site-secret".into()),
        "OTERYN_TURNSTILE_VERIFY_URL" => Some(endpoint.clone()),
        _ => std::env::var(key).ok(),
    })?
    .ok_or("Turnstile verifier")?;
    let app = shared_host_router(&db.pool)?.layer(axum::Extension(verifier));
    let restarted = shared_host_router(&db.pool)?;
    for (locale, code) in ["en", "pl"].into_iter().zip(codes) {
        let target = format!("/{locale}/admin/roles/confirm?view=active");
        let guard_redirect = confirmation_login(&app, &target, locale).await?;
        let encoded = guard_redirect
            .split_once('?')
            .ok_or("confirmation query")?
            .1;
        let alias = format!("/{locale}/mfa/login?{encoded}");
        let response = get(&app, &alias, locale, "").await?;
        assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
        let login = format!("/{locale}/login?{encoded}");
        assert_eq!(location(&response)?, login);
        let without_turnstile = html(get(&restarted, &alias, locale, "").await?).await?;
        assert!(!without_turnstile.contains("challenges.cloudflare.com"));
        assert_eq!(login_action(&without_turnstile)?, login);
        let (cookie, csrf, page) = form_page(get(&app, &login, locale, "").await?).await?;
        assert!(page.contains("challenges.cloudflare.com"));
        assert_eq!(login_action(&page)?, login);
        let rejected = password(&app, &login, locale, &cookie, &csrf, "test password").await?;
        assert_eq!(rejected.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let page = String::from_utf8(to_bytes(rejected.into_body(), 256 * 1024).await?.to_vec())?;
        assert_eq!(login_action(&page)?, login);
        let response = post(
            &app,
            &login,
            locale,
            &cookie,
            &[
                ("_csrf", csrf_token(&page)?),
                ("email", "operator@example.test"),
                ("password", "test password"),
                ("cf-turnstile-response", "fixture-proof"),
            ],
        )
        .await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        let authenticated = complete(
            &restarted,
            location(&response)?,
            locale,
            &session_cookie(&response)?,
            &code,
        )
        .await?;
        assert_eq!(location(&authenticated)?, target);
        assert_eq!(
            get(&app, &target, locale, &session_cookie(&authenticated)?)
                .await?
                .status(),
            StatusCode::OK
        );
        let unsafe_alias = format!(
            "/{locale}/mfa/login?next=https%3A%2F%2Foutside.example.test%2Fen%2Fadmin%2Froles%2Fconfirm"
        );
        let response = get(&app, &unsafe_alias, locale, "").await?;
        assert_eq!(location(&response)?, format!("/{locale}/login"));
    }
    stub.abort();
    db.close().await
}

#[tokio::test]
async fn postgres_confirmation_login_offers_mfa_and_preserves_retries() -> TestResult {
    let name = "staff_host::tests::continuations::postgres_confirmation_login_offers_mfa_and_preserves_retries";
    if !run_with_flags(
        name,
        "true",
        &[
            ("OTERYN_ACCOUNT_PASSKEYS", "true"),
            ("OTERYN_WEBAUTHN_RP_ID", "localhost"),
        ],
    )? {
        run_with_flags(name, "false", &[])?;
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let (account, codes) = seed_staff(&db.pool).await?;
    let app = shared_host_router(&db.pool)?;
    let restarted = shared_host_router(&db.pool)?;
    let target = "/pl/admin/roles/confirm";
    let login = confirmation_login(&app, target, "pl").await?;
    let passkey = "class=\"op-button\" href=\"/pl/account/passkeys\"";
    let public = html(get(&app, "/pl/login", "pl", "").await?).await?;
    assert_eq!(
        public.contains(passkey),
        std::env::var("OTERYN_ACCOUNT_PASSKEYS").as_deref() == Ok("true")
    );
    let (cookie, csrf, page) = form_page(get(&app, &login, "pl", "").await?).await?;
    assert!(!page.contains(passkey));
    let login_form = login_action(&page)?;
    let wrong = password(&app, login_form, "pl", &cookie, &csrf, "wrong").await?;
    assert_eq!(wrong.status(), StatusCode::FOUND);
    assert_eq!(location(&wrong)?, login_form);
    let retry = html(get(&restarted, location(&wrong)?, "pl", &cookie).await?).await?;
    let response = password(
        &restarted,
        login_action(&retry)?,
        "pl",
        &cookie,
        csrf_token(&retry)?,
        "test password",
    )
    .await?;
    let challenge = location(&response)?.to_owned();
    let pending = session_cookie(&response)?;
    let challenge_page = html(get(&app, &challenge, "pl", &pending).await?).await?;
    let challenge_csrf = csrf_token(&challenge_page)?;
    sqlx::query("UPDATE account_mfa_tokens SET expires_at=created_at+interval '1 microsecond' WHERE purpose='challenge' AND account_id=$1")
        .bind(account).execute(&db.pool).await?;
    for response in [
        get(&app, &challenge, "pl", &pending).await?,
        post(
            &app,
            &challenge,
            "pl",
            &pending,
            &[("_csrf", challenge_csrf), ("code", &codes[0])],
        )
        .await?,
        post(
            &app,
            "/pl/mfa/email",
            "pl",
            &pending,
            &[("_csrf", challenge_csrf)],
        )
        .await?,
    ] {
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(location(&response)?, login_form);
    }
    let retry = html(get(&app, login_form, "pl", &pending).await?).await?;
    let response = password(
        &app,
        login_action(&retry)?,
        "pl",
        &pending,
        csrf_token(&retry)?,
        "test password",
    )
    .await?;
    let pending = session_cookie(&response)?;
    let wrong_code = complete(&restarted, &challenge, "pl", &pending, "invalid").await?;
    assert_eq!(location(&wrong_code)?, challenge);
    let page = html(get(&restarted, &challenge, "pl", &pending).await?).await?;
    let completed = post(
        &restarted,
        &challenge,
        "pl",
        &pending,
        &[
            ("_csrf", csrf_token(&page)?),
            ("code", &codes[0]),
            ("remember", "yes"),
        ],
    )
    .await?;
    assert_eq!(location(&completed)?, target);
    assert_eq!(
        get(&restarted, target, "pl", &session_cookie(&completed)?)
            .await?
            .status(),
        StatusCode::OK
    );
    let replay = post(
        &app,
        &challenge,
        "pl",
        &pending,
        &[("_csrf", challenge_csrf), ("code", &codes[0])],
    )
    .await?;
    assert_eq!(replay.status(), StatusCode::FORBIDDEN);
    let device = completed
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter_map(|value| value.split_once(';'))
        .map(|(pair, _)| pair)
        .find(|pair| pair.starts_with("__Host-oteryn_mfa_device="))
        .ok_or("remembered device cookie")?;
    for expected in [target, challenge.as_str()] {
        let (cookie, csrf, page) = form_page(get(&app, &login, "pl", "").await?).await?;
        let response = password(
            &app,
            login_action(&page)?,
            "pl",
            &format!("{cookie}; {device}"),
            &csrf,
            "test password",
        )
        .await?;
        assert_eq!(location(&response)?, expected);
        if expected == target {
            assert_eq!(
                get(&restarted, target, "pl", &session_cookie(&response)?)
                    .await?
                    .status(),
                StatusCode::OK
            );
        } else {
            let completed = complete(
                &restarted,
                expected,
                "pl",
                &session_cookie(&response)?,
                &codes[1],
            )
            .await?;
            assert_eq!(location(&completed)?, target);
        }
    }
    db.close().await
}

fn hidden<'a>(page: &'a str, name: &str) -> TestResult<&'a str> {
    Ok(page
        .split_once(&format!("name=\"{name}\" value=\""))
        .and_then(|(_, rest)| rest.split_once('"'))
        .ok_or("missing form field")?
        .0)
}

fn invite_confirmation_link(page: &str, locale: &str) -> TestResult<String> {
    let path = format!("/{locale}/admin/roles/confirm");
    let (_, tail) = page
        .split_once(&format!("href=\"{path}"))
        .ok_or("missing confirmation link")?;
    Ok(format!(
        "{path}{}",
        tail.split_once('"')
            .ok_or("unterminated link")?
            .0
            .replace("&#38;", "&")
    ))
}

async fn confirm_invitation(
    app: &Router,
    restarted: &Router,
    page: &str,
    destination: &str,
    locale: &str,
    cookie: &str,
) -> TestResult<String> {
    let confirm = invite_confirmation_link(page, locale)?;
    let confirmation = html(get(app, &confirm, locale, cookie).await?).await?;
    let csrf = csrf_token(&confirmation)?;
    let submit = |password| [("_csrf", csrf), ("current_password", password)];
    let wrong = post(app, &confirm, locale, cookie, &submit("wrong")).await?;
    assert_eq!(wrong.status(), StatusCode::FOUND);
    assert_eq!(location(&wrong)?, confirm);
    let success = post(
        restarted,
        &confirm,
        locale,
        cookie,
        &submit("test password"),
    )
    .await?;
    assert_eq!(success.status(), StatusCode::FOUND);
    assert_eq!(location(&success)?, destination);
    let rotated = session_cookie(&success)?;
    assert_ne!(rotated, cookie);
    let replay = post(app, &confirm, locale, cookie, &submit("test password")).await?;
    assert_eq!(replay.status(), StatusCode::FORBIDDEN);
    for query in [
        "return_to=staff-invites&approval=invalid",
        "return_to=https://outside.example.test/",
    ] {
        let malformed = format!("/{locale}/admin/roles/confirm?{query}");
        assert_eq!(
            get(app, &malformed, locale, &rotated).await?.status(),
            StatusCode::BAD_REQUEST
        );
    }
    Ok(rotated)
}

#[tokio::test]
async fn postgres_confirmation_resumes_invitation_issuance_and_approval_with_fresh_csrf()
-> TestResult {
    let name = "staff_host::tests::continuations::postgres_confirmation_resumes_invitation_issuance_and_approval_with_fresh_csrf";
    if !run_with_flags(name, "true", &[])? {
        run_with_flags(name, "false", &[("OTERYN_ADMIN_PANEL", "false")])?;
        return Ok(());
    }
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let (issuer, codes) = seed_staff(&db.pool).await?;
    let app = shared_host_router(&db.pool)?;
    let restarted = shared_host_router(&db.pool)?;
    let issuer_cookie = finish_mfa(
        (&app, &restarted),
        HOST,
        "/en/login",
        "en",
        &codes[0],
        "/en/",
    )
    .await?;
    let invites = "/admin/staff-invites";
    let issue_path = "/admin/staff-invites?lang=en";
    let response = get(&app, issue_path, "en", &issuer_cookie).await?;
    if std::env::var("OTERYN_ADMIN_PANEL").as_deref() != Ok("true") {
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            get(
                &app,
                "/en/admin/roles/confirm?return_to=staff-invites",
                "en",
                &issuer_cookie
            )
            .await?
            .status(),
            StatusCode::NOT_FOUND
        );
        return db.close().await;
    }
    let issue_page = html(response).await?;
    let issuer_rotated = confirm_invitation(
        &app,
        &restarted,
        &issue_page,
        issue_path,
        "en",
        &issuer_cookie,
    )
    .await?;
    let fresh_issue = html(get(&restarted, issue_path, "en", &issuer_rotated).await?).await?;
    assert_ne!(csrf_token(&issue_page)?, csrf_token(&fresh_issue)?);
    let role: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE key='platform_admin'")
        .fetch_one(&db.pool)
        .await?;
    let role = role.to_string();
    let request_key = hidden(&fresh_issue, "request_key")?;
    let issue = |csrf| {
        [
            ("_csrf", csrf),
            ("request_key", request_key),
            ("role", role.as_str()),
            ("email", "recipient@example.test"),
            ("reason", "Invite another administrator"),
        ]
    };
    let stale = post(
        &app,
        issue_path,
        "en",
        &issuer_rotated,
        &issue(csrf_token(&issue_page)?),
    )
    .await?;
    assert_eq!(stale.status(), StatusCode::FORBIDDEN);
    for server in [&app, &restarted] {
        let response = post(
            server,
            issue_path,
            "en",
            &issuer_rotated,
            &issue(csrf_token(&fresh_issue)?),
        )
        .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
    }
    let (invite, created_by, approved_by): (Uuid, Uuid, Option<Uuid>) = sqlx::query_as(
        "SELECT id,invited_by,approved_by FROM staff_invites WHERE email='recipient@example.test'",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!((created_by, approved_by), (issuer, None));
    let approval_path = format!(
        "{invites}?lang=pl&approval={invite}&before={}",
        Uuid::now_v7()
    );
    assert_eq!(
        get(&app, &approval_path, "pl", &issuer_rotated)
            .await?
            .status(),
        StatusCode::FORBIDDEN
    );

    sqlx::query("UPDATE accounts SET email='issuer@example.test' WHERE id=$1")
        .bind(issuer)
        .execute(&db.pool)
        .await?;
    let (approver, codes) = seed_staff(&db.pool).await?;
    let approver_cookie = finish_mfa(
        (&app, &restarted),
        HOST,
        "/pl/login",
        "pl",
        &codes[0],
        "/pl/",
    )
    .await?;
    let approval_page = html(get(&app, &approval_path, "pl", &approver_cookie).await?).await?;
    let approver_rotated = confirm_invitation(
        &app,
        &restarted,
        &approval_page,
        &approval_path,
        "pl",
        &approver_cookie,
    )
    .await?;
    let fresh_approval =
        html(get(&restarted, &approval_path, "pl", &approver_rotated).await?).await?;
    assert_ne!(csrf_token(&approval_page)?, csrf_token(&fresh_approval)?);
    let approve_id = hidden(&fresh_approval, "approve")?;
    assert_eq!(approve_id, invite.to_string());
    let approve = |csrf| {
        [
            ("_csrf", csrf),
            ("approve", approve_id),
            ("reason", "Independent approval"),
        ]
    };
    let approve_path = "/admin/staff-invites?lang=pl";
    let stale = post(
        &app,
        approve_path,
        "pl",
        &approver_rotated,
        &approve(csrf_token(&approval_page)?),
    )
    .await?;
    assert_eq!(stale.status(), StatusCode::FORBIDDEN);
    let response = post(
        &app,
        approve_path,
        "pl",
        &approver_rotated,
        &approve(csrf_token(&fresh_approval)?),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let replay = post(
        &restarted,
        approve_path,
        "pl",
        &approver_rotated,
        &approve(csrf_token(&fresh_approval)?),
    )
    .await?;
    assert_eq!(replay.status(), StatusCode::FORBIDDEN);
    let approved: Option<Uuid> =
        sqlx::query_scalar("SELECT approved_by FROM staff_invites WHERE id=$1")
            .bind(invite)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(approved, Some(approver));
    let audits: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM audit_log WHERE target=$1 AND action LIKE 'staff.invite.%' ORDER BY action",
    ).bind(invite.to_string()).fetch_all(&db.pool).await?;
    assert_eq!(audits, ["staff.invite.approved", "staff.invite.created"]);
    db.close().await
}
