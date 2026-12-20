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
            render_markdown_with_tickets(&markdown, tickets, Some(&page)),
            render_public_markdown(&markdown, actions, "en", fallback, false, Some(&page)),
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
        );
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
    );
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
            );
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
            );
            assert!(html.contains(&format!("href=\"{href}\"")), "{href}");
        }
    }
    Ok(())
}
