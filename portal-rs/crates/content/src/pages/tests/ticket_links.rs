use super::*;

#[test]
fn ticket_destinations_resolve_against_the_public_page_origin() -> Result<(), url::ParseError> {
    let page = Url::parse("https://portal.example.test/en/pages/contact-guide")?;
    for href in [
        "/pl/support/tickets?state=open#list",
        "/en/support/tickets/create",
        "../support/tickets",
        "/en/other/%2e%2e/support/tickets",
        "HTTPS://PORTAL.EXAMPLE.TEST:443/pl/support/tickets",
        "//portal.example.test/en/support/tickets",
    ] {
        assert!(is_ticket_destination(href, Some(&page)), "{href}");
    }

    for href in [
        "/pl/support/tickets-guide",
        "support/tickets",
        "?next=/en/support/tickets",
        "#/en/support/tickets",
        "https://portal.example.test:444/en/support/tickets",
        "http://portal.example.test/en/support/tickets",
        "https://portal.example.test@external.example.test/pl/support/tickets",
        "//external.example.test/en/support/tickets",
    ] {
        assert!(!is_ticket_destination(href, Some(&page)), "{href}");
    }
    Ok(())
}

#[tokio::test]
async fn published_ticket_links_follow_availability_on_all_page_routes()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = pages_database().await?.ok_or("PostgreSQL required")?;
    let actor = legal_operator(&pool, "content_editor").await?;
    let staff = staff_router(
        pool.clone(),
        oteryn_admin::web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Identity(actor),
        oteryn_admin::web::PortalIdentity::configured(pool.clone()),
    );
    let editor = staff
        .clone()
        .oneshot(
            Request::get("/admin/pages/contact-guide/en")
                .header(header::HOST, "staff.test")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(editor.status(), StatusCode::OK);
    let cookie = editor.headers()[header::SET_COOKIE]
        .to_str()?
        .split(';')
        .next()
        .ok_or("missing session cookie")?
        .to_owned();
    crate::test_staff::browser(&pool, actor, &cookie).await?;

    let origin =
        std::env::var("OTERYN_PUBLIC_ORIGIN").unwrap_or_else(|_| "http://localhost:3000".into());
    let origin = origin.trim_end_matches('/');
    let (_, authority) = origin.split_once("://").ok_or("invalid test origin")?;
    let external = "https://external.example.test/en/support/tickets";
    let guide = "/en/support/tickets-guide";
    let mut editions = Vec::new();
    for (slug, relative) in [
        ("contact-guide", "../support/tickets"),
        ("faq-contact-guide", "../support/tickets"),
        ("support", "support/tickets"),
    ] {
        for lang in ["en", "pl"] {
            let ticket_links = [
                format!("/{lang}/support/tickets/create?draft=1#form"),
                format!("{origin}/{lang}/support/tickets"),
                format!("//{authority}/{lang}/support/tickets#replies"),
                relative.into(),
                format!("/{lang}/extra/../support/tickets"),
            ];
            let markdown = format!(
                "Other advice.\n\n[External]({external})\n\n[Guide]({guide})\n\n[Unsafe](javascript:alert%281%29)\n\n{}\n\n<a href=\"{}\">Inline HTML</a>",
                ticket_links[..4]
                    .iter()
                    .map(|link| format!("[Ticket]({link})"))
                    .collect::<Vec<_>>()
                    .join("\n\n"),
                ticket_links[4],
            );
            let edit_path = format!("/admin/pages/{slug}/{lang}");
            let editor = staff
                .clone()
                .oneshot(
                    Request::get(&edit_path)
                        .header(header::HOST, "staff.test")
                        .header(header::COOKIE, &cookie)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(editor.status(), StatusCode::OK);
            let html = String::from_utf8(to_bytes(editor.into_body(), 200_000).await?.to_vec())?;
            let csrf = page_hidden(&html, "_csrf")?;
            let expected_revision = page_hidden(&html, "expected_revision")?;
            let source_revision = page_hidden(&html, "reviewed_source_revision")?;
            for (token, status) in [
                ("bad", StatusCode::FORBIDDEN),
                (csrf.as_str(), StatusCode::SEE_OTHER),
                (csrf.as_str(), StatusCode::CONFLICT),
            ] {
                let form = url::form_urlencoded::Serializer::new(String::new())
                    .extend_pairs([
                        ("_csrf", token),
                        ("expected_revision", &expected_revision),
                        ("reviewed_source_revision", &source_revision),
                        ("title", "Contact guide"),
                        ("body", &markdown),
                        ("action", "save"),
                        ("published_at", "2020-01-01T00:00:00Z"),
                    ])
                    .finish();
                let response = staff
                    .clone()
                    .oneshot(
                        Request::post(&edit_path)
                            .header(header::HOST, "staff.test")
                            .header(header::ORIGIN, "https://staff.test")
                            .header(header::COOKIE, &cookie)
                            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                            .body(Body::from(form))?,
                    )
                    .await?;
                assert_eq!(response.status(), status, "{edit_path}");
            }
            let paths: &[_] = match slug {
                "contact-guide" => &["pages/contact-guide"],
                "faq-contact-guide" => &["faq/contact-guide", "pages/faq-contact-guide"],
                _ => &["support", "help"],
            };
            editions.push((slug, lang, markdown, ticket_links, paths));
        }
    }

    let mut mismatches = Vec::new();
    for (tickets, login) in [(false, false), (false, true), (true, false), (true, true)] {
        let app = router_with_actions(
            pool.clone(),
            PublicActions {
                tickets,
                login,
                ..PublicActions::default()
            },
        )
        .layer(axum::middleware::from_fn_with_state(
            oteryn_web::chrome::Shell {
                registry: oteryn_ui::Registry::default(),
                sessions: oteryn_web::session::SessionLayer::new(pool.clone()),
            },
            oteryn_web::chrome::middleware,
        ));
        for (slug, lang, _, links, paths) in &editions {
            for path in *paths {
                for signed_in in [false, true] {
                    let mut request = Request::get(format!("/{lang}/{path}"));
                    if signed_in {
                        request = request.header(header::COOKIE, &cookie);
                    }
                    let response = app.clone().oneshot(request.body(Body::empty())?).await?;
                    assert_eq!(response.status(), StatusCode::OK, "{lang}/{path}");
                    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
                    let html =
                        String::from_utf8(to_bytes(response.into_body(), 200_000).await?.to_vec())?;
                    for (index, link) in links.iter().enumerate() {
                        // The same FAQ can also be opened at its custom-page URL.
                        let expected_link = tickets && (login || signed_in);
                        if html.contains(&format!("href=\"{link}\"")) != expected_link {
                            mismatches.push(format!("{slug} /{lang}/{path} link {index}: tickets={tickets} login={login} signed_in={signed_in}"));
                        }
                    }
                    assert!(html.contains("Other advice."));
                    for safe in [external, guide] {
                        assert!(html.contains(&format!("href=\"{safe}\"")));
                    }
                    assert!(!html.contains("href=\"javascript:"));
                }
            }
        }
    }

    for (slug, lang, markdown, _, _) in editions {
        let saved: String = sqlx::query_scalar(
            "SELECT e.body FROM editorial_pages e JOIN pages p ON p.id=e.page_id
             WHERE p.slug=$1 AND e.locale=$2",
        )
        .bind(slug)
        .bind(lang)
        .fetch_one(&pool)
        .await?;
        assert_eq!(saved, markdown);
    }
    drop_pages_schema(root, pool, &schema).await?;
    assert!(mismatches.is_empty(), "{mismatches:#?}");
    Ok(())
}
