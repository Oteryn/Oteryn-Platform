use super::*;
use sha2::{Digest, Sha256};

const TEST: &str = "staff_host::tests::shared_return_tests::postgres_shared_host_staff_login_returns_to_guarded_page";
const CHILD: &str = "SHARED_STAFF_RETURN_TEST_CHILD";

fn app(pool: &PgPool) -> TestResult<Router> {
    let mut registry = oteryn_ui::Registry::default();
    registry.login = true;
    registry.account = true;
    oteryn_identity::navigation::register(&mut registry);
    let app = public_routes(pool.clone())
        .merge(oteryn_admin::web::configured_router(pool.clone())?)
        .merge(crate::login_http::configured_router(pool.clone()));
    let app = crate::mfa_http::configured(app, pool.clone(), None)?;
    let app = app.layer(middleware::from_fn_with_state(
        Shell {
            registry,
            sessions: SessionLayer::new(pool.clone()),
        },
        shell,
    ));
    let app = if let Some(link) = oteryn_admin::web::configured_dashboard_link(pool.clone())? {
        app.layer(axum::Extension(link))
    } else {
        app
    };
    configured(oteryn_web::secure_public(oteryn_web::register::configured(
        app,
    )))
}

fn browser(path: &str, lang: &str) -> Builder {
    Request::builder()
        .uri(path)
        .header(header::HOST, STAFF)
        .header(header::ACCEPT, "text/html")
        .header(header::ACCEPT_LANGUAGE, lang)
        .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 1234))))
}

async fn get(app: &Router, path: &str, lang: &str, cookie: &str) -> TestResult<Response> {
    Ok(app
        .clone()
        .oneshot(
            browser(path, lang)
                .header(header::COOKIE, cookie)
                .body(Body::empty())?,
        )
        .await?)
}

async fn post(
    app: &Router,
    path: &str,
    lang: &str,
    cookie: &str,
    fields: &[(&str, &str)],
) -> TestResult<Response> {
    Ok(app
        .clone()
        .oneshot(
            browser(path, lang)
                .method(Method::POST)
                .header(header::COOKIE, cookie)
                .header(header::ORIGIN, format!("https://{STAFF}"))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(serde_urlencoded::to_string(fields)?))?,
        )
        .await?)
}

#[tokio::test]
async fn postgres_shared_host_staff_login_returns_to_guarded_page() -> TestResult {
    let Ok(flag) = std::env::var(CHILD) else {
        for flag in ["true", "false"] {
            let child = std::process::Command::new(std::env::current_exe()?)
                .args([TEST, "--exact", "--nocapture"])
                .env(CHILD, flag)
                .env("OTERYN_ADMIN_PANEL", flag)
                .env("OTERYN_ADMIN_HOST", STAFF)
                .env("OTERYN_PUBLIC_ORIGIN", format!("https://{STAFF}:443/"))
                .env("OTERYN_ACCOUNT_LOGIN", "true")
                .env("OTERYN_ACCOUNT_MFA", "true")
                .env("OTERYN_MFA_KEY", "07".repeat(32))
                .status()?;
            assert!(child.success(), "OTERYN_ADMIN_PANEL={flag}");
        }
        return Ok(());
    };
    let enabled: bool = flag.parse()?;
    let db = database::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let codes = staff_recovery_codes(&db.pool).await?;
    for (case, lang, recovery_code) in [
        ("guarded", "en", &codes[0]),
        ("guarded", "pl", &codes[1]),
        ("invalid", "en", &codes[2]),
        ("plain", "pl", &codes[3]),
    ] {
        let first_app = app(&db.pool)?;
        let home = format!("/{lang}/");
        let public_login = format!("/{lang}/login");
        let destination = format!("/admin/roles?lang={lang}&view=active");
        let initial = get(&first_app, &destination, lang, "").await?;
        let login = if enabled {
            assert_eq!(initial.status(), StatusCode::SEE_OTHER);
            initial.headers()[header::LOCATION].to_str()?.to_owned()
        } else {
            assert_eq!(initial.status(), StatusCode::NOT_FOUND);
            format!("{public_login}?next=%2Fadmin%2Froles")
        };
        let sign_in = match case {
            "invalid" => format!(
                "{public_login}?{}",
                serde_urlencoded::to_string([("next", "/admin/%2E%2E/en/")])?
            ),
            _ => login,
        };
        let (cookie, csrf, html) = form_page(get(&first_app, &sign_in, lang, "").await?).await?;
        assert!(html.contains("id=\"portal-navigation\""));
        assert!(html.contains(&format!("action=\"{public_login}\"")));
        let mut csrf = if case == "plain" {
            // Visiting ordinary sign-in in the same browser abandons the previous intent.
            let response = get(&first_app, &public_login, lang, &cookie).await?;
            assert_eq!(response.status(), StatusCode::OK);
            let html = to_bytes(response.into_body(), 128 * 1024).await?;
            csrf_token(std::str::from_utf8(&html)?)?.to_owned()
        } else {
            csrf
        };

        if enabled && case == "guarded" && lang == "pl" {
            let response = post(
                &first_app,
                &public_login,
                lang,
                &cookie,
                &[
                    ("_csrf", &csrf),
                    ("email", "operator@example.test"),
                    ("password", "incorrect password"),
                ],
            )
            .await?;
            assert_eq!(response.status(), StatusCode::FOUND);
            let retry = response.headers()[header::LOCATION].to_str()?;
            let form = get(&first_app, retry, lang, &cookie).await?;
            assert_eq!(form.status(), StatusCode::OK);
            let html = to_bytes(form.into_body(), 128 * 1024).await?;
            csrf = csrf_token(std::str::from_utf8(&html)?)?.to_owned();
        }

        let response = post(
            &first_app,
            &public_login,
            lang,
            &cookie,
            &[
                ("_csrf", &csrf),
                ("email", "operator@example.test"),
                ("password", "test password"),
            ],
        )
        .await?;
        assert_eq!(response.status(), StatusCode::FOUND);
        let challenge = format!("/{lang}/mfa/challenge");
        assert_eq!(response.headers()[header::LOCATION], challenge);
        let pending_cookie = session_cookie(&response)?;
        assert_ne!(pending_cookie, cookie);

        drop(first_app);
        let restarted_app = app(&db.pool)?;
        let response = get(&restarted_app, &challenge, lang, &pending_cookie).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = to_bytes(response.into_body(), 128 * 1024).await?;
        let csrf = csrf_token(std::str::from_utf8(&html)?)?;
        if case == "guarded" && lang == "en" {
            if enabled {
                let guarded = get(&restarted_app, &destination, lang, &pending_cookie).await?;
                assert_eq!(guarded.status(), StatusCode::SEE_OTHER);
                assert_eq!(guarded.headers()[header::LOCATION], sign_in);
            }
            let refused = post(
                &restarted_app,
                &challenge,
                lang,
                &pending_cookie,
                &[("_csrf", "invalid"), ("code", recovery_code)],
            )
            .await?;
            assert_eq!(refused.status(), StatusCode::FORBIDDEN);
            let response = post(
                &restarted_app,
                &challenge,
                lang,
                &pending_cookie,
                &[("_csrf", csrf), ("code", "invalid")],
            )
            .await?;
            assert_eq!(response.status(), StatusCode::FOUND);
            assert_eq!(response.headers()[header::LOCATION], challenge);
        }
        let fields = [("_csrf", csrf), ("code", recovery_code.as_str())];
        let response = post(&restarted_app, &challenge, lang, &pending_cookie, &fields).await?;
        let expected = if enabled && case == "guarded" {
            &destination
        } else {
            &home
        };
        assert_eq!(
            response.headers()[header::LOCATION],
            expected.as_str(),
            "{case} {lang}"
        );
        assert_eq!(
            response.status(),
            if expected == &destination {
                StatusCode::SEE_OTHER
            } else {
                StatusCode::FOUND
            },
            "{case} {lang}"
        );
        let authenticated_cookie = session_cookie(&response)?;
        assert_ne!(authenticated_cookie, pending_cookie);
        let response = get(&restarted_app, expected, lang, &authenticated_cookie).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = to_bytes(response.into_body(), 128 * 1024).await?;
        let html = std::str::from_utf8(&html)?;
        assert!(html.contains(&format!("<html lang=\"{lang}\"")));
        if expected == &home {
            assert_eq!(html.contains("data-staff-dashboard"), enabled);
        }
        if !enabled {
            assert_eq!(
                get(&restarted_app, &destination, lang, &authenticated_cookie)
                    .await?
                    .status(),
                StatusCode::NOT_FOUND
            );
        }
        if case == "guarded" && enabled {
            let (_, token) = authenticated_cookie
                .split_once('=')
                .ok_or("session cookie")?;
            let stored: Option<String> = sqlx::query_scalar(
                "SELECT data->>'identity.staff_return' FROM web_sessions WHERE id_hash=$1",
            )
            .bind(Sha256::digest(token.as_bytes()).to_vec())
            .fetch_one(&db.pool)
            .await?;
            assert_eq!(stored, None);

            let replay = post(&restarted_app, &challenge, lang, &pending_cookie, &fields).await?;
            assert_eq!(replay.status(), StatusCode::FORBIDDEN);
        }
    }
    db.close().await
}
