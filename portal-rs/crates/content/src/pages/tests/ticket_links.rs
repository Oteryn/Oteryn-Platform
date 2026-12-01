use super::*;
use oteryn_admin::web::{PanelConfig, PortalIdentity};
use sha2::{Digest, Sha256};

type TestResult = Result<(), Box<dyn std::error::Error>>;

// Each setting gets a fresh process, as it does when starting the portal.
fn ticket_flag_processes(test: &str) -> Result<Option<bool>, Box<dyn std::error::Error>> {
    let module = module_path!()
        .split_once("::")
        .ok_or("missing crate name")?
        .1;
    let test = format!("{module}::{test}");
    if std::env::var("OTERYN_TEST_EDITORIAL_TICKET_LINKS").as_deref() == Ok("1") {
        return Ok(Some(
            std::env::var("OTERYN_SUPPORT_TICKETS").as_deref() == Ok("true"),
        ));
    }
    for value in [Some("true"), Some("false"), None] {
        let mut child = std::process::Command::new(std::env::current_exe()?);
        child
            .args(["--exact", &test, "--nocapture"])
            .env("OTERYN_TEST_EDITORIAL_TICKET_LINKS", "1")
            .env("OTERYN_PUBLIC_ORIGIN", "https://portal.test")
            .env("OTERYN_ADMIN_PANEL", "false")
            .env("OTERYN_NOTIFY_UNSUBSCRIBE_KEY", "7a".repeat(32))
            .env(
                "OTERYN_NOTIFY_UNSUBSCRIBE_URL",
                "https://portal.test/unsubscribe",
            )
            .env_remove("OTERYN_SUPPORT_TICKETS");
        if let Some(value) = value {
            child.env("OTERYN_SUPPORT_TICKETS", value);
        }
        assert!(child.status()?.success(), "{test}, flag={value:?}");
    }
    Ok(None)
}

async fn visit(
    app: &Router,
    path: &str,
    host: &str,
    expected: StatusCode,
) -> Result<String, Box<dyn std::error::Error>> {
    let response = app
        .clone()
        .oneshot(
            Request::get(path)
                .header("host", host)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), expected, "{path}");
    if expected == StatusCode::OK {
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    }
    Ok(String::from_utf8(
        to_bytes(response.into_body(), 200_000).await?.to_vec(),
    )?)
}

fn assert_link(html: &str, href: &str, expected: bool) {
    assert_eq!(
        html.contains(&format!("href=\"{href}\"")),
        expected,
        "{href}",
    );
}

fn assert_ticket_notice(html: &str, lang: &str, expected: bool) {
    let notice = text(lang, "tickets-unavailable");
    assert!(!notice.is_empty());
    assert_eq!(html.contains(&notice), expected);
}

#[tokio::test]
async fn unpublished_and_expired_help_ticket_actions_follow_flag() -> TestResult {
    let Some(enabled) =
        ticket_flag_processes("unpublished_and_expired_help_ticket_actions_follow_flag")?
    else {
        return Ok(());
    };
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = pages_database().await?.ok_or("PostgreSQL required")?;
    let app = configured_router(pool.clone())?;
    for expired in [false, true] {
        sqlx::query(
            "UPDATE editorial_pages
             SET published_at=CASE WHEN $1 THEN now()-interval '2 days' END,
                 expires_at=CASE WHEN $1 THEN now()-interval '1 day' END
             WHERE page_id IN (SELECT id FROM pages WHERE slug IN ('support','report-a-bug'))",
        )
        .bind(expired)
        .execute(&pool)
        .await?;
        for lang in ["pl", "en"] {
            for route in ["help", "support", "support/report-a-bug"] {
                let path = format!("/{lang}/{route}");
                let html = visit(&app, &path, "portal.test", StatusCode::OK).await?;
                assert!(html.contains(&format!("<html lang=\"{lang}\">")));
                assert_link(&html, &format!("/{lang}/forgot-password"), true);
                assert_link(&html, &format!("/{lang}/support/tickets/create"), enabled);
            }
        }
    }
    drop_pages_schema(root, pool, &schema).await?;
    Ok(())
}

#[tokio::test]
async fn seeded_help_bug_and_faq_ticket_actions_follow_flag() -> TestResult {
    let Some(enabled) =
        ticket_flag_processes("seeded_help_bug_and_faq_ticket_actions_follow_flag")?
    else {
        return Ok(());
    };
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = pages_database().await?.ok_or("PostgreSQL required")?;
    let read_editions = || {
        sqlx::query_scalar::<_, serde_json::Value>(
            "SELECT to_jsonb(e) FROM editorial_pages e
             JOIN pages p ON p.id=e.page_id
             WHERE p.slug IN ('support','report-a-bug','faq-ticket-replies')
             ORDER BY p.slug,e.locale",
        )
        .fetch_all(&pool)
    };
    let editions = read_editions().await?;
    assert_eq!(editions.len(), 6);
    let app = configured_router(pool.clone())?
        .merge(oteryn_support::tickets::configured_router(pool.clone())?);
    let player = legal_operator(&pool, "no-staff-role").await?;
    let token = oteryn_identity::mfa::random_token()?;
    let cookie = format!("{}={token}", oteryn_web::session::COOKIE_NAME);
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,
                                  idle_expires_at,absolute_expires_at,authorization_generation)
         SELECT $1,id,$2,'test',now()+interval '1 hour',now()+interval '1 day',native_security_generation
         FROM accounts WHERE id=$3",
    )
    .bind(Sha256::digest(token.as_bytes()).to_vec())
    .bind("a".repeat(64))
    .bind(player)
    .execute(&pool)
    .await?;
    for lang in ["pl", "en"] {
        for (route, recovery_link, create, list) in [
            ("help", "forgot-password", true, true),
            ("support", "forgot-password", true, true),
            ("support/report-a-bug", "support", true, false),
            ("faq/ticket-replies", "faq", false, true),
        ] {
            let html = visit(
                &app,
                &format!("/{lang}/{route}"),
                "portal.test",
                StatusCode::OK,
            )
            .await?;
            assert!(html.contains(&format!("<html lang=\"{lang}\">")));
            assert_ticket_notice(&html, lang, !enabled);
            assert_link(&html, &format!("/{lang}/{recovery_link}"), true);
            assert_link(
                &html,
                &format!("/{lang}/support/tickets/create"),
                enabled && create,
            );
            assert_link(&html, &format!("/{lang}/support/tickets"), enabled && list);
        }
        let faq = visit(&app, &format!("/{lang}/faq"), "portal.test", StatusCode::OK).await?;
        for slug in ["account-access", "client-download", "ticket-replies"] {
            assert_link(&faq, &format!("/{lang}/faq/{slug}"), true);
        }
        for suffix in ["", "/create"] {
            let path = format!("/{lang}/support/tickets{suffix}");
            let anonymous = if enabled {
                StatusCode::FORBIDDEN
            } else {
                StatusCode::NOT_FOUND
            };
            visit(&app, &path, "portal.test", anonymous).await?;
            let response = app
                .clone()
                .oneshot(
                    Request::get(&path)
                        .header(header::COOKIE, &cookie)
                        .body(Body::empty())?,
                )
                .await?;
            let player_status = if enabled {
                StatusCode::OK
            } else {
                StatusCode::NOT_FOUND
            };
            assert_eq!(response.status(), player_status, "{path}");
        }
        let retry = visit(
            &app,
            &format!("/{lang}/help"),
            "portal.test",
            StatusCode::OK,
        )
        .await?;
        assert_link(&retry, &format!("/{lang}/support/tickets/create"), enabled);
    }
    assert_eq!(read_editions().await?, editions);
    drop_pages_schema(root, pool, &schema).await?;
    Ok(())
}

#[tokio::test]
async fn custom_and_start_markdown_ticket_actions_follow_flag() -> TestResult {
    let Some(enabled) =
        ticket_flag_processes("custom_and_start_markdown_ticket_actions_follow_flag")?
    else {
        return Ok(());
    };
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = pages_database().await?.ok_or("PostgreSQL required")?;
    let app = configured_router(pool.clone())?;
    for lang in ["pl", "en"] {
        let custom = visit(
            &app,
            &format!("/{lang}/pages/faq-ticket-replies"),
            "portal.test",
            StatusCode::OK,
        )
        .await?;
        assert_link(&custom, &format!("/{lang}/support/tickets"), enabled);

        let relative = "support/tickets/create?from=start#form";
        let absolute = format!("https://portal.test/{lang}/support/tickets");
        let raw = format!("/{lang}/support/tickets/00000000-0000-0000-0000-000000000001");
        let external = format!("https://elsewhere.test/{lang}/support/tickets");
        let useful = format!("/{lang}/faq");
        let markdown = format!(
            "[Create][ticket]

[ticket]: {relative}

[Ticket list]({absolute})

<a href=\"{raw}\">Ticket detail</a>

[Read FAQ]({useful})

[External]({external})

<a href=\"javascript:bad()\">Unsafe URL</a>"
        );
        sqlx::query(
            "UPDATE editorial_pages SET body=$2 WHERE locale=$1
               AND page_id=(SELECT id FROM pages WHERE slug='getting-started')",
        )
        .bind(lang)
        .bind(&markdown)
        .execute(&pool)
        .await?;
        let start = visit(
            &app,
            &format!("/{lang}/start"),
            "portal.test",
            StatusCode::OK,
        )
        .await?;
        for href in [&raw, &absolute, relative] {
            assert_link(&start, href, enabled);
        }
        assert_link(&start, &useful, true);
        assert_link(&start, &external, true);
        assert_link(&start, "javascript:bad()", false);
        assert_ticket_notice(&start, lang, !enabled);
    }
    drop_pages_schema(root, pool, &schema).await?;
    Ok(())
}

#[tokio::test]
async fn staff_preview_ticket_actions_follow_flag_and_require_pages_access() -> TestResult {
    let Some(enabled) =
        ticket_flag_processes("staff_preview_ticket_actions_follow_flag_and_require_pages_access")?
    else {
        return Ok(());
    };
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = pages_database().await?.ok_or("PostgreSQL required")?;
    let editor = legal_operator(&pool, "content_editor").await?;
    let other_staff = legal_operator(&pool, "moderator").await?;
    let staff = |actor| {
        staff_router(
            pool.clone(),
            PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            Identity(actor),
            PortalIdentity::configured(pool.clone()),
        )
    };
    let editor_app = staff(editor);
    for lang in ["en", "pl"] {
        restore_support_revision(&editor_app, &pool, editor, lang).await?;
        let revision: i64 = sqlx::query_scalar(
            "SELECT (extract(epoch FROM e.updated_at)*1000000)::bigint
             FROM editorial_pages e JOIN pages p ON p.id=e.page_id
             WHERE p.slug='support' AND e.locale=$1",
        )
        .bind(lang)
        .fetch_one(&pool)
        .await?;
        let path = format!("/admin/pages/support/preview/{lang}/{revision}");
        let html = visit(&editor_app, &path, "staff.test", StatusCode::OK).await?;
        assert_link(&html, &format!("/{lang}/forgot-password"), true);
        assert_link(&html, &format!("/{lang}/support/tickets/create"), enabled);
        assert_link(&html, &format!("/{lang}/support/tickets"), enabled);
        assert_ticket_notice(&html, lang, !enabled);
        visit(
            &staff(other_staff),
            &path,
            "staff.test",
            StatusCode::FORBIDDEN,
        )
        .await?;
        let stale = format!("/admin/pages/support/preview/{lang}/0");
        visit(&editor_app, &stale, "staff.test", StatusCode::NOT_FOUND).await?;
    }
    drop_pages_schema(root, pool, &schema).await?;
    Ok(())
}

async fn restore_support_revision(
    app: &Router,
    pool: &PgPool,
    editor: Uuid,
    lang: &str,
) -> TestResult {
    let mut connection = pool.acquire().await?;
    crate::revisions::Target::Page {
        slug: "support",
        locale: lang,
    }
    .append(&mut connection, editor, None)
    .await?;
    drop(connection);
    let source: i64 = sqlx::query_scalar(
        "SELECT max(id) FROM editorial_revisions
         WHERE kind='page' AND object_key='support' AND locale=$1",
    )
    .bind(lang)
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "UPDATE editorial_pages SET body='New draft', published_at=NULL, updated_at=clock_timestamp()
         WHERE page_id=(SELECT id FROM pages WHERE slug='support') AND locale=$1",
    )
    .bind(lang)
    .execute(pool)
    .await?;

    let path = format!("/admin/pages/support/{lang}");
    let response = app
        .clone()
        .oneshot(
            Request::get(&path)
                .header("host", "staff.test")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()[header::SET_COOKIE]
        .to_str()?
        .split(';')
        .next()
        .ok_or("missing session cookie")?
        .to_owned();
    crate::test_staff::browser(pool, editor, &cookie).await?;
    let html = String::from_utf8(to_bytes(response.into_body(), 200_000).await?.to_vec())?;
    let csrf = page_hidden(&html, "_csrf")?;
    let expected_revision = page_hidden(&html, "expected_revision")?;
    let reviewed_source_revision = page_hidden(&html, "reviewed_source_revision")?;
    for (token, expected) in [
        ("bad", StatusCode::FORBIDDEN),
        (csrf.as_str(), StatusCode::SEE_OTHER),
        (csrf.as_str(), StatusCode::CONFLICT),
    ] {
        let body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("_csrf", token)
            .append_pair("expected_revision", &expected_revision)
            .append_pair("reviewed_source_revision", &reviewed_source_revision)
            .finish();
        let response = app
            .clone()
            .oneshot(
                Request::post(format!("{path}/revisions/{source}/restore"))
                    .header("host", "staff.test")
                    .header(header::COOKIE, &cookie)
                    .header(header::ORIGIN, "https://staff.test")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(body))?,
            )
            .await?;
        assert_eq!(response.status(), expected, "{path}");
    }
    let restored: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM editorial_revisions WHERE restored_from=$1 AND actor=$2",
    )
    .bind(source)
    .bind(editor)
    .fetch_one(pool)
    .await?;
    assert_eq!(restored, 1);
    Ok(())
}
