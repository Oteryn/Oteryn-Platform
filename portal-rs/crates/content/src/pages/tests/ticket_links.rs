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

#[test]
fn unavailable_ticket_links_are_stripped_in_every_spelling() -> Result<(), url::ParseError> {
    let page = Url::parse("https://portal.example.test/en/pages/contact-guide")?;
    let ticket_links = [
        "/en/support/tickets/create?draft=1#form",
        "https://portal.example.test/en/support/tickets",
        "//portal.example.test/en/support/tickets#replies",
        "../support/tickets",
        "/en/extra/../support/tickets",
        "/admin/support/tickets",
        "/admin/support/tickets/closed?state=closed",
    ];
    let safe = [
        "https://external.example.test/en/support/tickets",
        "/en/support/tickets-guide",
    ];
    let markdown = ticket_links
        .iter()
        .chain(&safe)
        .map(|link| format!("[Link]({link})"))
        .chain([format!("<a href=\"{}\">Inline HTML</a>", ticket_links[4])])
        .collect::<Vec<_>>()
        .join("\n\n");
    let fallback = "Tickets unavailable.";
    for tickets in [false, true] {
        let actions = PublicActions {
            tickets,
            ..PublicActions::default()
        };
        for html in [
            render_markdown_with_tickets(&markdown, tickets, Some(&page)).0,
            render_public_markdown(&markdown, actions, "en", fallback, false, Some(&page)).0,
        ] {
            for link in ticket_links {
                assert_eq!(
                    html.contains(&format!("href=\"{link}\"")),
                    tickets,
                    "{link}"
                );
            }
            for link in safe {
                assert!(html.contains(&format!("href=\"{link}\"")), "{link}");
            }
        }
    }
    Ok(())
}

#[test]
fn ticket_filter_keeps_only_an_available_recovery_action_from_omitted_copy() {
    let actions = PublicActions {
        password_reset: true,
        ..PublicActions::default()
    };
    let fallback = "Tickets are unavailable.";
    let ticket = "- [File a ticket](/en/support/tickets/create)";
    let reset = "href=\"/en/forgot-password\"";
    for (link, expected) in [
        (
            r#"<a href='/en/forgot-password?from=help'>Recover</a>"#,
            true,
        ),
        (r#"<a href='javascript:forgot-password'>Recover</a>"#, false),
        (
            r#"<script><a href='/en/forgot-password'>Recover</a></script>"#,
            false,
        ),
        (r#"`<a href='/en/forgot-password'>Recover</a>`"#, false),
    ] {
        let html = render_public_markdown(
            &format!("{ticket} or {link}"),
            actions,
            "en",
            fallback,
            false,
            None,
        )
        .0;
        assert_eq!(html.contains(reset), expected, "{link}");
        assert!(!html.contains("File a ticket"));
        assert!(html.contains(fallback));
    }

    let html = render_public_markdown(
        &format!(
            "{ticket} or [Recover](/en/forgot-password)\n\n[Reset password](/en/forgot-password)"
        ),
        actions,
        "en",
        fallback,
        false,
        None,
    )
    .0;
    assert_eq!(html.matches(reset).count(), 1);
    assert!(html.contains("Reset password"));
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
                "en",
                "",
                signup_available,
                Some(&base),
            )
            .0;
            assert_eq!(html.contains("href="), signup_available, "{href}");
        }
        for href in other_targets {
            let html = render_public_markdown(
                &format!("[Keep]({href})"),
                PublicActions::default(),
                "en",
                "",
                signup_available,
                Some(&base),
            )
            .0;
            assert!(html.contains(&format!("href=\"{href}\"")), "{href}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn staff_preview_ticket_actions_follow_flag_and_require_pages_access()
-> Result<(), Box<dyn std::error::Error>> {
    const CHILD: &str = "OTERYN_TEST_PAGE_PREVIEW_TICKETS";
    if std::env::var_os(CHILD).is_none() {
        let (_, module) = module_path!().split_once("::").ok_or("missing module")?;
        let test =
            format!("{module}::staff_preview_ticket_actions_follow_flag_and_require_pages_access");
        for setting in ["false", "true"] {
            assert!(
                std::process::Command::new(std::env::current_exe()?)
                    .args(["--exact", &test, "--nocapture"])
                    .env(CHILD, "1")
                    .env("OTERYN_SUPPORT_TICKETS", setting)
                    .env("OTERYN_PUBLIC_ORIGIN", "https://portal.test")
                    .status()?
                    .success()
            );
        }
        return Ok(());
    }
    let enabled = std::env::var("OTERYN_SUPPORT_TICKETS").as_deref() == Ok("true");
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = pages_database().await?.ok_or("PostgreSQL required")?;
    let editor = legal_operator(&pool, "content_editor").await?;
    let moderator = legal_operator(&pool, "moderator").await?;
    let staff = |actor| {
        staff_router(
            pool.clone(),
            oteryn_admin::web::PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            Identity(actor),
            oteryn_admin::web::PortalIdentity::configured(pool.clone()),
        )
    };
    for lang in ["en", "pl"] {
        let ticket = format!("/{lang}/support/tickets/create");
        let recovery = format!("/{lang}/forgot-password");
        let revision: i64 = sqlx::query_scalar(
            "UPDATE editorial_pages SET body=$1
             WHERE page_id=(SELECT id FROM pages WHERE slug='support') AND locale=$2
             RETURNING (extract(epoch FROM updated_at)*1000000)::bigint",
        )
        .bind(format!(
            "[Ticket](https://portal.test{ticket})\n\n[Recovery]({recovery})"
        ))
        .bind(lang)
        .fetch_one(&pool)
        .await?;
        let visit = async |actor, revision| {
            staff(actor)
                .oneshot(
                    Request::get(format!("/admin/pages/support/preview/{lang}/{revision}"))
                        .header(header::HOST, "staff.test")
                        .body(Body::empty())?,
                )
                .await
                .map_err(Into::<Box<dyn std::error::Error>>::into)
        };
        let preview = visit(editor, revision).await?;
        assert_eq!(preview.status(), StatusCode::OK);
        assert_eq!(preview.headers()[header::CACHE_CONTROL], "no-store");
        let html = String::from_utf8(to_bytes(preview.into_body(), 200_000).await?.to_vec())?;
        assert_eq!(
            html.contains(&format!("href=\"https://portal.test{ticket}\"")),
            enabled
        );
        assert!(html.contains(&format!("href=\"{recovery}\"")));
        assert_eq!(
            html.contains(&text(lang, "faq-tickets-unavailable")),
            !enabled
        );
        assert_eq!(
            visit(moderator, revision).await?.status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(visit(editor, 0).await?.status(), StatusCode::NOT_FOUND);
    }
    drop_pages_schema(root, pool, &schema).await?;
    Ok(())
}

#[tokio::test]
async fn custom_and_start_pages_explain_unavailable_ticket_links()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = pages_database().await?.ok_or("PostgreSQL required")?;
    let page: Uuid = sqlx::query_scalar(
        "INSERT INTO pages (id, slug) VALUES (uuidv7(), 'contact-guide') RETURNING id",
    )
    .fetch_one(&pool)
    .await?;
    for lang in ["en", "pl"] {
        let ticket = format!("/{lang}/support/tickets/create");
        let other = "https://outside.example.test/en/support/tickets";
        let body = format!("[Ticket]({ticket})\n\n[External]({other})");
        sqlx::query(
            "INSERT INTO editorial_pages (page_id, locale, title, body, published_at, source_revision)
             VALUES ($1, $2, 'Contact guide', $3, now(),
                     COALESCE((SELECT revision FROM editorial_pages WHERE page_id=$1 AND locale='en'), 1))",
        )
        .bind(page)
        .bind(lang)
        .bind(&body)
        .execute(&pool)
        .await?;
        sqlx::query(
            "UPDATE editorial_pages SET body=$1
             WHERE page_id=(SELECT id FROM pages WHERE slug='getting-started') AND locale=$2",
        )
        .bind(body)
        .bind(lang)
        .execute(&pool)
        .await?;
    }
    for enabled in [false, true] {
        let app = router_with_actions(
            pool.clone(),
            PublicActions {
                login: true,
                tickets: enabled,
                ..PublicActions::default()
            },
        );
        for lang in ["en", "pl"] {
            for path in ["pages/contact-guide", "start"] {
                let response = app
                    .clone()
                    .oneshot(Request::get(format!("/{lang}/{path}")).body(Body::empty())?)
                    .await?;
                assert_eq!(response.status(), StatusCode::OK, "{lang}/{path}");
                let html =
                    String::from_utf8(to_bytes(response.into_body(), 200_000).await?.to_vec())?;
                assert_eq!(
                    html.contains(&format!("href=\"/{lang}/support/tickets/create\"")),
                    enabled,
                );
                assert!(html.contains("href=\"https://outside.example.test/en/support/tickets\""));
                assert_eq!(
                    html.contains(&text(lang, "faq-tickets-unavailable")),
                    !enabled
                );
            }
        }
    }
    drop_pages_schema(root, pool, &schema).await?;
    Ok(())
}
