use super::*;

#[tokio::test]
async fn published_start_filters_signup_links() -> Result<(), Box<dyn std::error::Error>> {
    published_signup_links("getting-started", &["start"]).await
}

#[tokio::test]
async fn published_help_filters_signup_links() -> Result<(), Box<dyn std::error::Error>> {
    published_signup_links("support", &["help", "support"]).await?;
    published_signup_links("report-a-bug", &["support/report-a-bug"]).await
}

#[tokio::test]
async fn published_seeded_faq_filters_signup_links() -> Result<(), Box<dyn std::error::Error>> {
    published_signup_links(
        "faq-account-access",
        &["faq/account-access", "pages/faq-account-access"],
    )
    .await?;
    published_signup_links("faq-ticket-replies", &["faq/ticket-replies"]).await
}

#[tokio::test]
async fn published_custom_faq_filters_signup_links() -> Result<(), Box<dyn std::error::Error>> {
    published_signup_links(
        "faq-signup-guide",
        &["faq/signup-guide", "pages/faq-signup-guide"],
    )
    .await
}

#[tokio::test]
async fn published_custom_page_filters_signup_links() -> Result<(), Box<dyn std::error::Error>> {
    published_signup_links("signup-guide", &["pages/signup-guide"]).await
}

#[tokio::test]
async fn published_other_reserved_pages_filter_signup_links()
-> Result<(), Box<dyn std::error::Error>> {
    for (slug, path) in [
        ("rules", "rules"),
        ("server-information", "server-information"),
        ("terms-of-service", "legal/terms"),
        ("privacy-policy", "legal/privacy"),
        ("cookie-policy", "legal/cookies"),
    ] {
        published_signup_links(slug, &[path]).await?;
    }
    Ok(())
}

async fn published_signup_links(
    slug: &str,
    paths: &[&str],
) -> Result<(), Box<dyn std::error::Error>> {
    use oteryn_web::{AppState, chrome, register::SignupAvailable, session::SessionLayer};

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = pages_database().await?.ok_or("PostgreSQL required")?;
    legal::install(&pool, Some("testing")).await?;
    let preview_version = oteryn_identity::consents::PLACEHOLDER_LEGAL_VERSION;
    let consents = ConsentConfig::published(preview_version.into(), preview_version.into(), true);
    let origin = std::env::var("OTERYN_PUBLIC_ORIGIN")
        .unwrap_or_else(|_| "http://localhost:3000".to_owned());
    let origin = origin.trim_end_matches('/');
    let authority = origin
        .split_once("://")
        .ok_or("public origin has no scheme")?
        .1;
    let relative = if paths[0].contains('/') {
        "../register"
    } else {
        "register"
    };

    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO pages (id,slug) VALUES (uuidv7(),$1)
         ON CONFLICT (slug) DO UPDATE SET slug=EXCLUDED.slug RETURNING id",
    )
    .bind(slug)
    .fetch_one(&pool)
    .await?;
    for lang in ["en", "pl"] {
        let title = format!("Published signup guide {lang}");
        let body = format!(
            "Editorial content {lang}. [Keep reading](/{lang}/help#safe)\n\n\
             [Absolute signup]({origin}/{lang}/register?from=editorial#join)\n\n\
             - [Local signup](/{lang}/register?local)\n\
             - [External signup](https://external.example.test/{lang}/register)\n\n\
             [Relative signup]({relative}?relative)\n\n\
             ## [Network signup](//{authority}/{lang}/register#network)\n\n\
             <a href=\"{origin}/{lang}/register?from=html\">HTML signup</a>\n\n\
             [Refuse unsafe scheme](javascript:alert%281%29)"
        );
        sqlx::query(
            "INSERT INTO editorial_pages (page_id,locale,title,body,published_at,source_revision)
             VALUES ($1,$2,$3,$4,'2020-01-01',
                     COALESCE((SELECT revision FROM editorial_pages WHERE page_id=$1 AND locale='en'),1))
             ON CONFLICT (page_id,locale) DO UPDATE
             SET title=EXCLUDED.title,body=EXCLUDED.body,published_at=EXCLUDED.published_at,
                 source_revision=EXCLUDED.source_revision",
        )
        .bind(id)
        .bind(lang)
        .bind(title)
        .bind(body)
        .execute(&pool)
        .await?;
    }
    let stored = async || {
        sqlx::query_as::<_, (String, serde_json::Value)>(
            "SELECT locale,to_jsonb(e) FROM editorial_pages e WHERE page_id=$1 ORDER BY locale",
        )
        .bind(id)
        .fetch_all(&pool)
        .await
    };
    let original = stored().await?;

    let editor = if slug == "getting-started" {
        sqlx::query("UPDATE registration_abuse_policy SET enabled=true WHERE singleton")
            .execute(&pool)
            .await?;
        for lang in ["en", "pl"] {
            consents.check_publication(&pool, lang).await?;
        }
        Some(legal_operator(&pool, "content_editor").await?)
    } else {
        None
    };
    let mut editor_cookie = None;
    // New router instances model a restart with a different startup decision.
    for signup in [false, true, false] {
        let mut registry = oteryn_ui::Registry::default();
        registry.login = true;
        registry.registration = signup;
        let app =
            oteryn_web::router_with_portal_entry_points(AppState { db: pool.clone() }, "static")
                .merge(router(pool.clone()))
                .layer(axum::Extension(consents.clone()))
                .layer(axum::middleware::from_fn_with_state(
                    chrome::Shell {
                        registry,
                        sessions: SessionLayer::new(pool.clone()),
                    },
                    chrome::middleware,
                ))
                .layer(axum::Extension(SignupAvailable(signup)));
        for lang in ["en", "pl"] {
            for path in paths {
                let response = app
                    .clone()
                    .oneshot(Request::get(format!("/{lang}/{path}")).body(Body::empty())?)
                    .await?;
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
                assert_eq!(response.headers()[header::CONTENT_LANGUAGE], lang);
                let html =
                    String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
                for href in [
                    format!("{origin}/{lang}/register?from=editorial#join"),
                    format!("/{lang}/register?local"),
                    format!("{relative}?relative"),
                    format!("//{authority}/{lang}/register#network"),
                    format!("{origin}/{lang}/register?from=html"),
                ] {
                    assert_eq!(
                        html.contains(&format!("href=\"{href}\"")),
                        signup,
                        "{lang}/{path}: {href}"
                    );
                }
                assert_eq!(html.contains("Absolute signup"), signup, "{lang}/{path}");
                assert_eq!(html.contains("Local signup"), signup, "{lang}/{path}");
                assert!(html.contains(&format!("Editorial content {lang}.")));
                assert!(html.contains(&format!("href=\"/{lang}/help#safe\"")));
                assert!(html.contains(&format!(
                    "href=\"https://external.example.test/{lang}/register\""
                )));
                assert!(!html.contains("href=\"javascript:"));
            }
            if let Some(editor) = editor {
                for path in ["/register".into(), format!("/{lang}/register")] {
                    let response = app
                        .clone()
                        .oneshot(Request::get(path).body(Body::empty())?)
                        .await?;
                    assert_eq!(
                        response.status(),
                        if signup {
                            StatusCode::OK
                        } else {
                            StatusCode::SERVICE_UNAVAILABLE
                        }
                    );
                    if signup && editor_cookie.is_none() {
                        let cookie = response.headers()[header::SET_COOKIE]
                            .to_str()?
                            .split_once(';')
                            .ok_or("missing session cookie attributes")?
                            .0
                            .to_owned();
                        crate::test_staff::browser(&pool, editor, &cookie).await?;
                        editor_cookie = Some(cookie);
                    }
                    let html =
                        String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
                    assert_eq!(html.contains("name=\"email\""), signup);
                }
                if let Some(cookie) = &editor_cookie {
                    let guide = app
                        .clone()
                        .oneshot(
                            Request::get(format!("/{lang}/start"))
                                .header(header::COOKIE, cookie)
                                .body(Body::empty())?,
                        )
                        .await?;
                    assert_eq!(guide.status(), StatusCode::OK);
                    let html =
                        String::from_utf8(to_bytes(guide.into_body(), 100_000).await?.to_vec())?;
                    assert_eq!(html.contains("Absolute signup"), signup);
                    let form = app
                        .clone()
                        .oneshot(
                            Request::get(format!("/{lang}/register"))
                                .header(header::COOKIE, cookie)
                                .body(Body::empty())?,
                        )
                        .await?;
                    assert_eq!(
                        form.status(),
                        if signup {
                            StatusCode::SEE_OTHER
                        } else {
                            StatusCode::SERVICE_UNAVAILABLE
                        }
                    );
                }
            }
        }
        assert_eq!(stored().await?, original);
    }
    drop_pages_schema(root, pool, &schema).await?;
    Ok(())
}

#[test]
fn signup_link_filter_resolves_paths_and_compares_origins() -> Result<(), url::ParseError> {
    let base = Url::parse("https://portal.example.test/en/pages/guide")?;
    let signup_targets = [
        "/register?source=guide",
        "/pl/register#new-account",
        "../register",
        "https://PORTAL.example.test:443/en/register",
        "//portal.example.test/pl/register",
        "/en/pages/../register",
    ];
    let other_targets = [
        "register",
        "#register",
        "/en/register/check-inbox",
        "https://portal.example.test:8443/en/register",
        "https://portal.example.test.other.test/en/register",
        "https://other.test/en/register",
    ];
    for signup_available in [false, true] {
        for href in signup_targets {
            let html = render_public_markdown(
                &format!("[Join]({href})"),
                PublicActions::default(),
                signup_available,
                Some(base.clone()),
            );
            assert_eq!(html.contains("href="), signup_available, "{href}");
        }
        for href in other_targets {
            let html = render_public_markdown(
                &format!("[Keep]({href})"),
                PublicActions::default(),
                signup_available,
                Some(base.clone()),
            );
            assert!(html.contains(&format!("href=\"{href}\"")), "{href}");
        }
    }
    Ok(())
}
