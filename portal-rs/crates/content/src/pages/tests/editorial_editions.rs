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
            ..PublicActions::default()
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
                reason: "Review page change".into(),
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
            reason: "Review page change".into(),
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
                        AND after->>'locale'=$3 AND after->>'reason'='Review page change'
                        AND NOT (after ?| ARRAY['title','body'])
                        AND NOT (before ?| ARRAY['title','body'])
                 )",
            )
            .bind(slug)
            .bind(editor)
            .bind(locale)
            .fetch_one(&pool)
            .await?;
            assert!(saved, "{slug}/{locale}");
        }
        let scheduled: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_log
              WHERE target=$1 AND actor=$2 AND action='cms.page.scheduled'
                AND before->'en'->>'published_at' IS NULL
                AND before->'pl'->>'published_at' IS NULL
                AND NOT (before->'en' ?| ARRAY['title','body'])
                AND NOT (before->'pl' ?| ARRAY['title','body'])
                AND after->>'reason'='Review page change'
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

#[tokio::test]
async fn seed_baselines_recover_first_schedules_and_legacy_audits()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = unmigrated_pages_database()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL is required for the seed history test")?;
    oteryn_db::MIGRATOR.run_to(20261202103000, &pool).await?;
    let editor = legal_operator(&pool, "content_editor").await?;
    let mut context = CheckContext::new(editor);
    context.session_proof = Some(crate::test_staff::proof(&pool, editor).await?);
    context.require_staff_mfa = true;
    context.mfa_verified = true;
    let auth = MutationAuthorization::new(Arc::new(Authorizer::new(
        pool.clone(),
        oteryn_admin::web::PortalIdentity::configured(pool.clone()),
    )));
    let original: Vec<(String, String, serde_json::Value)> = sqlx::query_as(
        "SELECT p.slug, e.locale, to_jsonb(e)
         FROM editorial_pages e JOIN pages p ON p.id=e.page_id
         ORDER BY p.slug, e.locale",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(original.len(), 16);
    super::legacy_schedule_audit(&pool, editor, "getting-started").await?;
    for start in ["2030-05-10T12:00:00Z", "2030-05-11T12:00:00Z"] {
        let (schedule_revision, translation_revision) = sqlx::query_as(
            "SELECT en.updated_at::text, pl.updated_at::text
             FROM pages p
             JOIN editorial_pages en ON en.page_id=p.id AND en.locale='en'
             JOIN editorial_pages pl ON pl.page_id=p.id AND pl.locale='pl'
             WHERE p.slug='getting-started'",
        )
        .fetch_one(&pool)
        .await?;
        let form = PageForm {
            reason: "Review page change".into(),
            action: "schedule".into(),
            schedule_revision,
            translation_revision,
            schedule_at: start.into(),
            ..PageForm::default()
        };
        persist(&pool, &auth, context, "getting-started", "en", &form).await?;
    }

    let mut tx = pool.begin().await?;
    // Exercise both PostgreSQL's legacy timestamp representation and a null delete after-image.
    sqlx::raw_sql(
        "SET LOCAL TIME ZONE 'Europe/Warsaw';
         INSERT INTO audit_log (action, target, before, after, request_id)
         SELECT CASE e.locale WHEN 'en' THEN 'cms.page.saved' ELSE 'cms.page.deleted' END,
                p.slug, to_jsonb(e) || jsonb_build_object('published_at', e.published_at::text),
                CASE e.locale WHEN 'en' THEN jsonb_build_object('locale', e.locale, 'title', 'Edited')
                    ELSE 'null'::jsonb END, uuidv7()
         FROM editorial_pages e JOIN pages p ON p.id=e.page_id WHERE p.slug='server-information';
         UPDATE editorial_pages SET title='Edited', updated_at=clock_timestamp()
         WHERE page_id=(SELECT id FROM pages WHERE slug='server-information') AND locale='en';
         DELETE FROM editorial_pages
         WHERE page_id=(SELECT id FROM pages WHERE slug='server-information') AND locale='pl';

         INSERT INTO audit_log (action, target, before, after, request_id)
         SELECT 'cms.page.saved', p.slug, to_jsonb(e) || '{\"published_at\":\"2026-02-31T00:00:00Z\"}',
                jsonb_build_object('locale',e.locale), uuidv7()
         FROM editorial_pages e JOIN pages p ON p.id=e.page_id WHERE p.slug='rules' AND e.locale='en';
         UPDATE editorial_pages SET title='Unverified edit', updated_at=clock_timestamp()
         WHERE page_id=(SELECT id FROM pages WHERE slug='rules') AND locale='en';",
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    // Model an existing rescheduled baseline, an original baseline and a regular staff revision.
    let previous: Vec<serde_json::Value> = sqlx::query_scalar(
        "WITH inserted AS (
             INSERT INTO editorial_revisions (kind, object_key, locale, saved_at, baseline, snapshot)
             SELECT 'page', p.slug, e.locale, e.updated_at, p.slug <> 'server-information', to_jsonb(e)
             FROM editorial_pages e JOIN pages p ON p.id=e.page_id
             WHERE (p.slug, e.locale) IN (('getting-started','en'), ('support','pl'), ('server-information','en'))
             RETURNING *
         )
         SELECT to_jsonb(inserted) FROM inserted ORDER BY id",
    )
    .fetch_all(&pool)
    .await?;

    // The last recovery migration; later migrations may seed further pages of their own.
    oteryn_db::MIGRATOR.run_to(20261207100530, &pool).await?;
    let preserved: Vec<serde_json::Value> = sqlx::query_scalar(
        "SELECT to_jsonb(r) FROM editorial_revisions r WHERE id <= $1 ORDER BY id",
    )
    .bind(
        previous
            .last()
            .and_then(|row| row["id"].as_i64())
            .ok_or("missing prior history")?,
    )
    .fetch_all(&pool)
    .await?;
    let recovered: Vec<(String, String, serde_json::Value)> = sqlx::query_as(
        "SELECT object_key, locale, snapshot || jsonb_build_object(
                    'created_at', (snapshot->>'created_at')::timestamptz,
                    'updated_at', (snapshot->>'updated_at')::timestamptz,
                    'published_at', (snapshot->>'published_at')::timestamptz)
         FROM editorial_revisions
         WHERE kind='page' AND baseline AND saved_at=(snapshot->>'created_at')::timestamptz
         ORDER BY object_key, locale",
    )
    .fetch_all(&pool)
    .await?;
    let history_count: i64 = sqlx::query_scalar("SELECT count(*) FROM editorial_revisions")
        .fetch_one(&pool)
        .await?;
    // The remaining migrations must still apply on top of the recovered history.
    oteryn_db::migrate(&pool).await?;
    drop_pages_schema(root, pool, &schema).await?;
    assert_eq!(preserved, previous);
    let expected: Vec<_> = original
        .into_iter()
        .filter(|(slug, locale, _)| (slug.as_str(), locale.as_str()) != ("rules", "en"))
        .collect();
    assert_eq!(
        recovered
            .iter()
            .map(|(slug, locale, _)| (slug, locale))
            .collect::<Vec<_>>(),
        expected
            .iter()
            .map(|(slug, locale, _)| (slug, locale))
            .collect::<Vec<_>>(),
    );
    assert_eq!(recovered, expected);
    assert_eq!(
        usize::try_from(history_count)?,
        previous.len() + expected.len() - 1
    );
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
