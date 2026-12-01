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
    let app = router(pool.clone());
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

    oteryn_db::migrate(&pool).await?;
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

#[tokio::test]
async fn recovered_seed_history_compares_and_pages_chronologically()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = unmigrated_pages_database()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL is required for the seed history test")?;
    oteryn_db::MIGRATOR.run_to(20261202103000, &pool).await?;
    let actor = legal_operator(&pool, "content_editor").await?;
    let (_, cookie) = crate::test_staff::proof_with_cookie(&pool, actor).await?;
    let app = |admin_panel, account| {
        router(pool.clone()).merge(staff_router(
            pool.clone(),
            oteryn_admin::web::PanelConfig {
                admin_panel,
                host: "staff.test".into(),
            },
            Identity(account),
            oteryn_admin::web::PortalIdentity::configured(pool.clone()),
        ))
    };
    let get = async |app: Router, path: &str, host: &str, cookie: &str, status| {
        let response = app
            .oneshot(
                Request::get(path)
                    .header(header::HOST, host)
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), status, "{path}");
        Ok::<_, Box<dyn std::error::Error>>(String::from_utf8(
            to_bytes(response.into_body(), 200_000).await?.to_vec(),
        )?)
    };
    let post = async |path: &str, form: &str, csrf: &str, fields: &str, status| {
        let revision = page_hidden(form, "expected_revision")?
            .replace('+', "%2B")
            .replace(' ', "%20");
        let source = page_hidden(form, "reviewed_source_revision")?;
        let response = app(true, actor)
            .oneshot(
                Request::post(path)
                    .header(header::HOST, "staff.test")
                    .header(header::ORIGIN, "https://staff.test")
                    .header(header::COOKIE, &cookie)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(format!(
                        "_csrf={csrf}&expected_revision={revision}&reviewed_source_revision={source}{fields}"
                    )))?,
            )
            .await?;
        assert_eq!(response.status(), status, "{path}");
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    let staff = async |path: &str| {
        get(
            app(true, actor),
            path,
            "staff.test",
            &cookie,
            StatusCode::OK,
        )
        .await
    };
    let edit_path = |locale| format!("/admin/pages/getting-started/{locale}");
    for locale in ["en", "pl"] {
        let path = edit_path(locale);
        let form = staff(&path).await?;
        post(
            &path,
            &form,
            &page_hidden(&form, "_csrf")?,
            "&action=save&title=Staff+edit&body=Staff+edit&published_at=2020-01-01T00:00:00Z",
            StatusCode::SEE_OTHER,
        )
        .await?;
    }

    oteryn_db::migrate(&pool).await?;
    let moderator = legal_operator(&pool, "moderator").await?;
    let (_, moderator_cookie) = crate::test_staff::proof_with_cookie(&pool, moderator).await?;
    // Check the public Polish edition before restoring and changing its English source.
    for (locale, seed_title, other_locale) in [
        ("pl", "Pierwsze kroki", "en"),
        ("en", "Getting started", "pl"),
    ] {
        let path = edit_path(locale);
        let history = format!("{path}/revisions");
        let ids: (i64, i64) = sqlx::query_as(
            "SELECT min(id) FILTER (WHERE NOT baseline), min(id) FILTER (WHERE baseline)
             FROM editorial_revisions WHERE kind='page' AND object_key='getting-started' AND locale=$1",
        )
        .bind(locale)
        .fetch_one(&pool)
        .await?;
        let (edit, seed) = ids;
        assert!(seed > edit, "recovered seed must have the later ID");
        for disabled_path in [&path, &history] {
            get(
                app(false, actor),
                disabled_path,
                "staff.test",
                &cookie,
                StatusCode::NOT_FOUND,
            )
            .await?;
        }
        let public = get(
            app(false, actor),
            &format!("/{locale}/start"),
            "public.test",
            "",
            StatusCode::OK,
        )
        .await?;
        assert!(public.contains("<h1>Staff edit</h1>"));
        assert!(!public.contains(&history));
        get(
            app(true, moderator),
            &history,
            "staff.test",
            &moderator_cookie,
            StatusCode::FORBIDDEN,
        )
        .await?;
        assert!(staff(&path).await?.contains(&format!("href=\"{history}\"")));
        let first = staff(&history).await?;
        assert_eq!(page_hidden(&first, "from")?, seed.to_string(), "{locale}");
        assert_eq!(page_hidden(&first, "to")?, edit.to_string(), "{locale}");
        let edit_heading = format!("<h3>#{edit} · Staff edit</h3>");
        let seed_heading = format!("<h3>#{seed} · {seed_title}</h3>");
        assert!(
            first.find(&edit_heading).ok_or("missing edit")?
                < first.find(&seed_heading).ok_or("missing seed")?
        );
        let comparison = staff(&format!(
            "{history}?from={}&to={}",
            page_hidden(&first, "from")?,
            page_hidden(&first, "to")?,
        ))
        .await?;
        assert!(comparison.contains(&format!("\n{seed_title}</textarea></del>")));
        assert!(comparison.contains("\nStaff edit</textarea></ins>"));

        // Put a timestamp tie across the page boundary, including the original edit.
        let mut ties: Vec<i64> = sqlx::query_scalar(
            "INSERT INTO editorial_revisions (kind, object_key, locale, saved_at, snapshot)
             SELECT kind, object_key, locale, saved_at, snapshot
             FROM editorial_revisions CROSS JOIN generate_series(1, 10) WHERE id=$1 RETURNING id",
        )
        .bind(edit)
        .fetch_all(&pool)
        .await?;
        ties.sort_unstable_by(|a, b| b.cmp(a));
        let boundary = ties[9];
        let first = staff(&history).await?;
        let mut previous = 0;
        for id in ties {
            let position = first
                .find(&format!("<h3>#{id} · Staff edit</h3>"))
                .ok_or("missing edit with tied timestamp")?;
            assert!(position > previous);
            previous = position;
        }
        assert!(!first.contains(&edit_heading) && !first.contains(&seed_heading));
        let next = format!("{history}?before={boundary}");
        assert!(first.contains(&format!("rel=\"next\" href=\"{next}\"")));
        let older = staff(&next).await?;
        assert_eq!(older.matches("<h3>#").count(), 2);
        assert!(
            older.find(&edit_heading).ok_or("missing edit")?
                < older.find(&seed_heading).ok_or("missing seed")?
        );
        assert_eq!(page_hidden(&older, "before")?, boundary.to_string());
        assert_eq!(page_hidden(&older, "from")?, seed.to_string());
        assert_eq!(page_hidden(&older, "to")?, edit.to_string());
        assert!(older.contains(&format!("href=\"{history}\"")));
        assert!(!older.contains("rel=\"next\""));
        let oldest = staff(&format!("{history}?before={edit}")).await?;
        assert_eq!(oldest.matches("<h3>#").count(), 1);
        assert!(oldest.contains(&seed_heading));

        for (path, status) in [
            (format!("{history}?before=0"), StatusCode::BAD_REQUEST),
            (format!("{history}?from={seed}"), StatusCode::BAD_REQUEST),
            (
                format!("{history}?before={}", i64::MAX),
                StatusCode::NOT_FOUND,
            ),
            (
                format!("{}/revisions?before={seed}", edit_path(other_locale)),
                StatusCode::NOT_FOUND,
            ),
            (
                format!(
                    "{}/revisions?from={seed}&to={edit}",
                    edit_path(other_locale)
                ),
                StatusCode::NOT_FOUND,
            ),
        ] {
            get(app(true, actor), &path, "staff.test", &cookie, status).await?;
        }

        let restore = format!("{history}/{seed}/restore");
        assert!(oldest.contains(&format!("method=\"post\" action=\"{restore}\"")));
        let csrf = page_hidden(&oldest, "_csrf")?;
        for (token, status) in [
            ("invalid", StatusCode::FORBIDDEN),
            (&csrf, StatusCode::SEE_OTHER),
            (&csrf, StatusCode::CONFLICT),
        ] {
            post(&restore, &oldest, token, "", status).await?;
        }
        let restored: Vec<(String, String)> = sqlx::query_as(
            "SELECT e.title, r.snapshot->>'title' FROM editorial_pages e
             JOIN pages p ON p.id=e.page_id
             JOIN editorial_revisions r ON r.kind='page' AND r.object_key=p.slug AND r.locale=e.locale
             WHERE p.slug='getting-started' AND e.locale=$1 AND r.restored_from=$2",
        )
        .bind(locale)
        .bind(seed)
        .fetch_all(&pool)
        .await?;
        assert_eq!(restored, [(seed_title.into(), seed_title.into())]);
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
