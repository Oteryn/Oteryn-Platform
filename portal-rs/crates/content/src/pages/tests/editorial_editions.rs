use super::*;
use axum::http::header;
use oteryn_admin::rbac::{Authorizer, CheckContext, MutationAuthorization};
use std::sync::Arc;

struct EditorialDraft {
    slug: &'static str,
    public_path: &'static str,
    next_step: &'static str,
    editions: [(&'static str, &'static str); 2],
}

macro_rules! edition {
    ($slug:literal, $route:literal, $link:literal) => {
        EditorialDraft {
            slug: $slug,
            public_path: $route,
            next_step: $link,
            editions: [
                (
                    "en",
                    include_str!(concat!(
                        env!("CARGO_MANIFEST_DIR"),
                        "/../../../docs/content/portal-editorial/",
                        $slug,
                        ".en.md"
                    )),
                ),
                (
                    "pl",
                    include_str!(concat!(
                        env!("CARGO_MANIFEST_DIR"),
                        "/../../../docs/content/portal-editorial/",
                        $slug,
                        ".pl.md"
                    )),
                ),
            ],
        }
    };
}

const EDITIONS: [EditorialDraft; 4] = [
    edition!("getting-started", "start", "faq"),
    edition!("server-information", "server-information", "start"),
    edition!("support", "support", "forgot-password"),
    edition!(
        "report-a-bug",
        "support/report-a-bug",
        "support/tickets/create"
    ),
];

fn fields(markdown: &str) -> Result<(&str, &str), &'static str> {
    markdown
        .strip_prefix("# ")
        .and_then(|content| content.split_once("\n\n"))
        .ok_or("CMS draft must start with a title followed by a blank line and the body")
}

#[test]
fn editorial_drafts_render_localized_headings_and_next_steps() -> Result<(), &'static str> {
    for EditorialDraft {
        slug,
        next_step,
        editions,
        ..
    } in EDITIONS
    {
        assert!(reserved(slug) && !legal(slug));
        for (locale, markdown) in editions {
            let (title, body) = fields(markdown)?;
            assert!(!title.trim().is_empty() && title.chars().count() <= 200);
            assert!(!body.trim().is_empty() && body.chars().count() <= 100_000);
            let html = render_markdown(body);
            assert!(html.contains("<h2>"), "{slug}/{locale}");
            assert!(html.contains("<p>"), "{slug}/{locale}");
            assert!(
                html.contains(&format!("href=\"/{locale}/{next_step}\"")),
                "{slug}/{locale}"
            );
            if slug == "report-a-bug" {
                assert!(html.contains("<ol>") && html.contains("<li>"));
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn editorial_drafts_publish_as_audited_bilingual_pairs()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some((root, pool, schema)) = pages_database().await? else {
        return Ok(());
    };
    let editor = legal_operator(&pool, "content_editor").await?;
    let mut context = CheckContext::new(editor);
    context.session_proof = Some(crate::test_staff::proof(&pool, editor).await?);
    context.require_staff_mfa = true;
    context.mfa_verified = true;
    let auth = MutationAuthorization::new(Arc::new(Authorizer::new(
        pool.clone(),
        oteryn_admin::web::PortalIdentity::configured(pool.clone()),
    )));
    // pages.rs:363 uses the shell's registration mount when rendering signup links.
    let mut registry = oteryn_ui::Registry::default();
    registry.login = true;
    registry.registration = true;
    let app = oteryn_web::router_with_portal_entry_points(
        oteryn_web::AppState { db: pool.clone() },
        "static",
    )
    .merge(router_with_actions(
        pool.clone(),
        PublicActions {
            tickets: true,
            password_reset: true,
            worlds: true,
            login: true,
        },
    ))
    .layer(axum::middleware::from_fn_with_state(
        oteryn_web::chrome::Shell {
            registry,
            sessions: oteryn_web::session::SessionLayer::new(pool.clone()),
        },
        oteryn_web::chrome::middleware,
    ));
    let app = oteryn_web::register::configured(app)
        .layer(axum::Extension(oteryn_web::register::SignupAvailable(true)));
    let disabled = router_with_actions(pool.clone(), PublicActions::default());
    let start = time::OffsetDateTime::now_utc() - time::Duration::minutes(1);
    let start = start.format(&time::format_description::well_known::Rfc3339)?;
    let expected_window = crate::editorial::Window::parse(&start, "")?;
    let audit_start = serde_json::to_value(expected_window.start)?;

    for EditorialDraft {
        slug,
        public_path: path,
        editions,
        ..
    } in EDITIONS
    {
        for (locale, markdown) in editions {
            let (title, body) = fields(markdown)?;
            let draft = PageForm {
                title: title.to_owned(),
                body: body.to_owned(),
                action: "save".into(),
                ..PageForm::default()
            };
            persist_current(&pool, &auth, context, slug, locale, &draft).await?;
            let html = read_public(&app, locale, path).await?;
            assert!(!html.contains(&render_markdown(body)), "{slug}/{locale}");
        }

        let (english, polish): (String, String) = sqlx::query_as(
            "SELECT en.updated_at::text, pl.updated_at::text
               FROM pages p
               JOIN editorial_pages en ON en.page_id=p.id AND en.locale='en'
               JOIN editorial_pages pl ON pl.page_id=p.id AND pl.locale='pl'
              WHERE p.slug=$1 AND pl.source_revision=en.revision",
        )
        .bind(slug)
        .fetch_one(&pool)
        .await?;
        let schedule = PageForm {
            action: "schedule".into(),
            schedule_revision: english,
            translation_revision: polish,
            schedule_at: start.clone(),
            ..PageForm::default()
        };
        persist(&pool, &auth, context, slug, "en", &schedule).await?;

        for (locale, markdown) in editions {
            let (title, body) = fields(markdown)?;
            let html = read_public(&app, locale, path).await?;
            let rendered = render_markdown(body);
            assert!(
                html.contains(&format!("<h1>{title}</h1>")),
                "{slug}/{locale}"
            );
            assert!(html.contains(&rendered), "{slug}/{locale}");
            if slug == "support" {
                assert!(read_public(&app, locale, "help").await?.contains(&rendered));
                for path in [path, "help"] {
                    let limited = read_public(&disabled, locale, path).await?;
                    assert!(limited.contains(&format!("<h1>{title}</h1>")));
                    assert!(!limited.contains(&format!("href=\"/{locale}/support/tickets")));
                    assert!(!limited.contains(&format!("href=\"/{locale}/forgot-password")));
                    assert!(limited.contains(&format!("href=\"/{locale}/support/report-a-bug\"")));
                }
            }
            let saved: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                     SELECT 1 FROM audit_log
                      WHERE target=$1 AND actor=$2 AND action='cms.page.saved'
                        AND after->>'locale'=$3 AND after->>'title'=$4 AND after->>'body'=$5
                 )",
            )
            .bind(slug)
            .bind(editor)
            .bind(locale)
            .bind(title)
            .bind(body)
            .fetch_one(&pool)
            .await?;
            assert!(saved, "{slug}/{locale}");
        }
        let scheduled: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_log
              WHERE target=$1 AND actor=$2 AND action='cms.page.scheduled'
                AND before->'en'->>'published_at' IS NULL
                AND before->'pl'->>'published_at' IS NULL
                AND after->'published_at'=$3",
        )
        .bind(slug)
        .bind(editor)
        .bind(&audit_start)
        .fetch_one(&pool)
        .await?;
        assert_eq!(scheduled, 1, "{slug}");
    }

    drop_pages_schema(root, pool, &schema).await?;
    Ok(())
}

async fn read_public(
    app: &Router,
    locale: &str,
    path: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let response = app
        .clone()
        .oneshot(Request::get(format!("/{locale}/{path}")).body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK, "{locale}/{path}");
    assert_eq!(response.headers()[header::CONTENT_LANGUAGE], locale);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    Ok(String::from_utf8(
        to_bytes(response.into_body(), 200_000).await?.to_vec(),
    )?)
}
