mod editorial_editions;
mod faq_actions;
mod ticket_links;

use super::staff::{LegalEdition, PageForm, SaveError, persist, publish_legal_edition};
use super::*;
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use oteryn_admin::rbac::Error;
use oteryn_identity::consents::ConsentConfig;
use tower::ServiceExt;
use uuid::Uuid;
#[test]
fn input_boundaries() {
    assert!(valid_slug("welcome-2"));
    for slug in ["", "../rules", "two--parts", "<script>", "UPPER"] {
        assert!(!valid_slug(slug));
    }
    assert!(reserved("terms-of-service"));
    assert!(legal("privacy-policy"));
    assert!(!legal("welcome"));
    assert!(!text("pl", "unavailable").is_empty());
    assert!(!text("en", "unavailable").is_empty());
}
async fn pages_database() -> Result<Option<(PgPool, PgPool, String)>, Box<dyn std::error::Error>> {
    let database = pages_schema().await?;
    if let Some((_, pool, _)) = &database {
        oteryn_db::migrate(pool).await?;
    }
    Ok(database)
}

async fn pages_schema() -> Result<Option<(PgPool, PgPool, String)>, Box<dyn std::error::Error>> {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("skipping PostgreSQL pages test: PORTAL_TEST_DATABASE_URL unset");
        return Ok(None);
    };
    let root = PgPool::connect(&url).await?;
    let schema = format!("pages_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await?;
    let path = format!("SET search_path TO {schema}");
    let pool = sqlx::postgres::PgPoolOptions::new()
        .after_connect(move |c, _| {
            let path = path.clone();
            Box::pin(async move {
                sqlx::query(sqlx::AssertSqlSafe(path)).execute(c).await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    Ok(Some((root, pool, schema)))
}

async fn unmigrated_pages_database()
-> Result<Option<(PgPool, PgPool, String)>, Box<dyn std::error::Error>> {
    pages_schema().await
}
async fn drop_pages_schema(root: PgPool, pool: PgPool, schema: &str) -> Result<(), sqlx::Error> {
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, schema).await?;
    Ok(())
}

#[tokio::test]
async fn faq_lists_only_current_published_editions() -> Result<(), Box<dyn std::error::Error>> {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = pages_database()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL is required for the FAQ test")?;
    let app = router_with_actions(
        pool.clone(),
        PublicActions {
            login: true,
            tickets: true,
            worlds: true,
            password_reset: true,
            ..PublicActions::default()
        },
    );
    let visit = async |path: String, expected| {
        let response = app
            .clone()
            .oneshot(Request::get(path).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), expected);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        Ok::<_, Box<dyn std::error::Error>>(String::from_utf8(
            to_bytes(response.into_body(), 100_000).await?.to_vec(),
        )?)
    };
    let seeded: Vec<String> = sqlx::query_scalar(
        "SELECT substring(slug FROM 5) FROM pages WHERE slug LIKE 'faq-%' ORDER BY slug",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(seeded.len(), 171);
    // Every edition keeps its first version, so staff can restore it after an edit.
    let without_history: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM editorial_pages e JOIN pages p ON p.id = e.page_id
          WHERE p.slug LIKE 'faq-%' AND p.slug <> ALL($1) AND NOT EXISTS (
              SELECT FROM editorial_revisions r
               WHERE r.kind = 'page' AND r.object_key = p.slug AND r.locale = e.locale
                 AND r.baseline AND r.snapshot = to_jsonb(e))",
    )
    .bind(
        [
            "faq-account-access",
            "faq-client-download",
            "faq-ticket-replies",
        ]
        .as_slice(),
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(without_history, 0);
    for lang in ["en", "pl"] {
        let index = visit(format!("/{lang}/faq"), StatusCode::OK).await?;
        // The overview leads to every main topic, its subtopics and two short lists.
        let topics = [
            "account",
            "payments",
            "coins",
            "gameplay",
            "technical",
            "rules",
        ];
        let headings: Vec<_> = topics
            .into_iter()
            .map(|topic| {
                index.find(&format!(
                    "<h3><a href=\"/{lang}/faq?topic={topic}\">{}</a></h3>",
                    text(lang, &format!("faq-topic-{topic}"))
                ))
            })
            .collect();
        assert!(headings.iter().all(Option::is_some) && headings.is_sorted());
        for shown in [
            "/faq?topic=account-lost",
            "/faq?topic=houses",
            "/faq/account-access",
            "/faq/account-create",
            "/support/tickets/create",
        ] {
            assert!(
                index.contains(&format!("href=\"/{lang}{shown}\"")),
                "{shown}"
            );
        }
        assert!(index.contains(&format!("<h2>{}</h2>", text(lang, "faq-hot"))));
        assert!(!index.contains(&text(lang, "faq-trail")));
        // Following the topic links from the overview reaches every seeded question.
        let mut waiting: Vec<String> = topics.into_iter().map(str::to_owned).collect();
        let mut reached = std::collections::HashSet::new();
        let mut listed = std::collections::HashSet::new();
        while let Some(topic) = waiting.pop() {
            if !reached.insert(topic.clone()) {
                continue;
            }
            let page = visit(format!("/{lang}/faq?topic={topic}"), StatusCode::OK).await?;
            assert!(page.contains(&format!(
                "<h1>{}</h1>",
                text(lang, &format!("faq-topic-{topic}"))
            )));
            assert!(page.contains(&format!("href=\"/{lang}/faq\"")));
            assert!(!page.contains(&text(lang, "faq-other")), "{topic}");
            for link in page.split(&format!("href=\"/{lang}/faq?topic=")).skip(1) {
                let (key, _) = link.split_once('"').ok_or("open link")?;
                waiting.push(key.to_owned());
            }
            for link in page.split(&format!("href=\"/{lang}/faq/")).skip(1) {
                let (slug, _) = link.split_once('"').ok_or("open link")?;
                listed.insert(slug.to_owned());
            }
        }
        assert_eq!(listed.len(), seeded.len());
        assert!(seeded.iter().all(|slug| listed.contains(slug)));
        // The words may be in the title or the answer, in any case, without Polish marks.
        let (words, answer) = if lang == "en" {
            ("PASSWORD%20mailbox", "password-email")
        } else {
            ("HASLA%20skrzynki", "password-email")
        };
        let results = visit(format!("/{lang}/faq?q={words}"), StatusCode::OK).await?;
        assert!(results.contains(&format!("href=\"/{lang}/faq/{answer}\"")));
        assert!(!results.contains(&format!("href=\"/{lang}/faq/game-prey\"")));
        let nothing = visit(format!("/{lang}/faq?q=%22%3Cb%3Eqqqq"), StatusCode::OK).await?;
        assert!(nothing.contains(&text(lang, "faq-no-results")));
        assert!(!nothing.contains("<b>qqqq"));
        visit(
            format!("/{lang}/faq?q={}", "a".repeat(101)),
            StatusCode::BAD_REQUEST,
        )
        .await?;
        visit(format!("/{lang}/faq?topic=nothing"), StatusCode::NOT_FOUND).await?;
        visit(
            format!("/{lang}/faq?topic=houses&page=1"),
            StatusCode::NOT_FOUND,
        )
        .await?;
        for slug in &seeded {
            let answer = visit(format!("/{lang}/faq/{slug}"), StatusCode::OK).await?;
            // Links stay in the language of the page.
            let other = if lang == "en" { "pl" } else { "en" };
            let (_, article) = answer.split_once("<article").ok_or("missing answer")?;
            let (article, _) = article.split_once("</article>").ok_or("open answer")?;
            assert!(!article.contains(&format!("href=\"/{other}/")), "{slug}");
            // A link to another answer leads to one that exists.
            for link in article.split(&format!("href=\"/{lang}/faq/")).skip(1) {
                let (target, _) = link.split_once('"').ok_or("open link")?;
                assert!(seeded.iter().any(|known| known == target), "{slug}");
            }
            // The trail leads back to the subtopic, which names its other questions.
            assert!(answer.contains(&format!("href=\"/{lang}/faq\"")), "{slug}");
            assert!(answer.contains(&format!("href=\"/{lang}/faq?topic=")));
            assert!(answer.contains(&text(lang, "faq-not-helpful")));
        }
        let detail = visit(format!("/{lang}/faq/account-access"), StatusCode::OK).await?;
        assert!(detail.contains(&format!("href=\"/{lang}/forgot-password\"")));
        assert!(!detail.contains("<p> </p>"));
        for above in ["account", "account-lost", "password-lost"] {
            assert!(detail.contains(&format!("href=\"/{lang}/faq?topic={above}\"")));
        }
        assert!(detail.contains(&format!("href=\"/{lang}/faq/password-email\"")));
        let start = visit(format!("/{lang}/start"), StatusCode::OK).await?;
        assert!(start.contains(&format!("href=\"/{lang}/faq\"")));
        for invalid in ["Bad--Slug".to_owned(), "a".repeat(157)] {
            visit(format!("/{lang}/faq/{invalid}"), StatusCode::NOT_FOUND).await?;
        }
        visit(format!("/{lang}/faq?page=-1"), StatusCode::BAD_REQUEST).await?;
        visit(format!("/{lang}/faq?page=1001"), StatusCode::BAD_REQUEST).await?;
        visit(format!("/{lang}/faq?page=1"), StatusCode::NOT_FOUND).await?;
    }

    let id: Uuid = sqlx::query_scalar("SELECT id FROM pages WHERE slug = 'faq-account-access'")
        .fetch_one(&pool)
        .await?;
    // A new English revision requires review of the previously published translation.
    sqlx::query("UPDATE editorial_pages SET revision = nextval('editorial_page_revision_seq') WHERE page_id = $1 AND locale = 'en'")
        .bind(id)
        .execute(&pool)
        .await?;
    visit("/en/faq/account-access".into(), StatusCode::OK).await?;
    visit("/pl/faq/account-access".into(), StatusCode::NOT_FOUND).await?;
    let polish = visit("/pl/faq?topic=password-lost".into(), StatusCode::OK).await?;
    assert!(polish.contains("/pl/faq/password-email"));
    assert!(!polish.contains("/pl/faq/account-access"));
    for scheduled in [Some("2099-01-01T00:00:00Z"), None] {
        sqlx::query("UPDATE editorial_pages SET published_at = $2::text::timestamptz WHERE page_id = $1 AND locale = 'en'")
            .bind(id)
            .bind(scheduled)
            .execute(&pool)
            .await?;
        visit("/en/faq/account-access".into(), StatusCode::NOT_FOUND).await?;
        assert!(
            !visit("/en/faq?topic=password-lost".into(), StatusCode::OK)
                .await?
                .contains("/en/faq/account-access")
        );
    }

    sqlx::query(
        "WITH added AS (
            INSERT INTO pages(id,slug)
            SELECT uuidv7(), 'faq-test-' || lpad(n::text, 3, '0')
            FROM generate_series(1, 101) n
            RETURNING id, slug
        )
        INSERT INTO editorial_pages(page_id,locale,title,body,published_at)
        SELECT id,'en',slug,'Test answer',now() FROM added",
    )
    .execute(&pool)
    .await?;
    // Questions that no subtopic lists stay reachable, one page at a time.
    let first = visit("/en/faq?topic=rules".into(), StatusCode::OK).await?;
    assert!(first.contains(&text("en", "faq-other")));
    assert!(first.contains("href=\"/en/faq?topic=reporting\""));
    assert!(first.contains("?topic=rules&#38;page=1\" rel=\"next\""));
    assert!(first.contains("href=\"/en/faq/test-100\""));
    assert!(!first.contains("href=\"/en/faq/test-101\""));
    let second = visit("/en/faq?topic=rules&page=1".into(), StatusCode::OK).await?;
    assert!(second.contains("?topic=rules&#38;page=0\" rel=\"prev\""));
    assert!(second.contains("href=\"/en/faq/test-101\""));
    assert!(!second.contains("href=\"/en/faq/test-100\""));
    assert!(!second.contains("rel=\"next\""));
    visit("/en/faq?topic=rules&page=2".into(), StatusCode::NOT_FOUND).await?;
    assert!(
        !visit("/en/faq?topic=account".into(), StatusCode::OK)
            .await?
            .contains("/en/faq/test-")
    );
    let unlisted = visit("/en/faq/test-001".into(), StatusCode::OK).await?;
    assert!(unlisted.contains("href=\"/en/faq?topic=rules\""));
    let found = visit("/en/faq?q=test%20answer".into(), StatusCode::OK).await?;
    assert!(found.contains("?q=test+answer&#38;page=1\" rel=\"next\""));
    let rest = visit("/en/faq?q=test+answer&page=1".into(), StatusCode::OK).await?;
    assert!(rest.contains("?q=test+answer&#38;page=0\" rel=\"prev\""));
    visit("/en/faq?q=test+answer&page=9".into(), StatusCode::NOT_FOUND).await?;

    drop_pages_schema(root, pool, &schema).await?;
    Ok(())
}

#[tokio::test]
async fn relabeled_placeholder_pages_show_localized_draft_notice()
-> Result<(), Box<dyn std::error::Error>> {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = pages_database()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL is required for the legal renderer test")?;
    for profile in [None, Some("production"), Some("preprod")] {
        assert!(matches!(
            legal::install(&pool, profile).await,
            Err(oteryn_admin::rbac::Error::InvalidInput)
        ));
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM pages WHERE slug IN ('terms-of-service','privacy-policy','cookie-policy')",
        )
            .fetch_one(&pool)
            .await?,
        0
    );
    assert_eq!(legal::install(&pool, Some("testing")).await?, 3);
    let app = router(pool.clone());
    for (english, polish, visible) in [
        ("KRS 0000000000", "KRS 0000000000", "KRS 0000000000"),
        (
            "Tax ID (NIP) (000) 000-00-00",
            "NIP (000) 000-00-00",
            "(000) 000-00-00",
        ),
        (
            "Tax ID (NIP) <strong>000</strong>&#8209;000&#x2011;00‑00",
            "NIP 000‑000‑00‑00",
            "‑00",
        ),
        (
            "Service terms.\n\n![Tax ID (NIP) 000-000-00-00](/missing-image.png)",
            "Warunki świadczenia usług.\n\n<img src='/missing-image.png' alt='NIP 000-000-00-00'>",
            "000-000-00-00",
        ),
        (
            "Tax ID (NIP) PL 123-456-78-03",
            "NIP 123-456-78-03",
            "123-456-78-03",
        ),
        (
            "Operator: {{operator}}",
            "Dane operatora: {{operator}}",
            "{{operator}}",
        ),
    ] {
        sqlx::query(
            "UPDATE editorial_pages SET legal_version='relabeled-v1',
             body=CASE WHEN locale='pl' THEN $1 ELSE $2 END",
        )
        .bind(polish)
        .bind(english)
        .execute(&pool)
        .await?;
        for (locale, notice) in [
            ("en", "Draft — operator data will be replaced."),
            ("pl", "Wersja robocza — dane operatora zostaną zastąpione."),
        ] {
            for path in ["terms", "privacy", "cookies"] {
                let response = app
                    .clone()
                    .oneshot(Request::get(format!("/{locale}/legal/{path}")).body(Body::empty())?)
                    .await?;
                assert_eq!(response.status(), StatusCode::OK);
                let html =
                    String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
                assert!(html.contains("role=\"note\""));
                assert!(html.contains(notice));
                assert!(
                    html.contains(visible),
                    "operator identifier stays in the rendered page"
                );
            }
        }
    }
    sqlx::query(
        "UPDATE editorial_pages SET title = CASE WHEN locale = 'pl' THEN $1 ELSE $2 END
         WHERE page_id = (SELECT id FROM pages WHERE slug = 'terms-of-service')",
    )
    .bind("Warunki korzystania z portalu")
    .bind("Portal Terms and Conditions")
    .execute(&pool)
    .await?;
    for (locale, title) in [
        ("pl", "Warunki korzystania z portalu"),
        ("en", "Portal Terms and Conditions"),
    ] {
        let response = app
            .clone()
            .oneshot(Request::get(format!("/{locale}/legal/terms")).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
        assert!(html.contains(&format!("<h1>{title}</h1>")));
    }
    drop_pages_schema(root, pool, &schema).await?;
    Ok(())
}

#[tokio::test]
async fn postgres_installer_preserves_preexisting_draft_and_history_and_audits_once()
-> Result<(), Box<dyn std::error::Error>> {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = pages_database()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL is required for the legal installer test")?;
    let draft: Uuid = sqlx::query_scalar(
        "INSERT INTO pages(id,slug) VALUES (uuidv7(),'terms-of-service') RETURNING id",
    )
    .fetch_one(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO editorial_pages(page_id,locale,title,body)
         VALUES ($1,'en','Staff draft','Staff draft body')",
    )
    .bind(draft)
    .execute(&pool)
    .await?;
    let history: Uuid = sqlx::query_scalar(
        "INSERT INTO pages(id,slug) VALUES (uuidv7(),'privacy-policy') RETURNING id",
    )
    .fetch_one(&pool)
    .await?;
    let snapshot = serde_json::json!({"title":"Archived privacy notice","body":"Prior staff content","effective":"2026-11-05"});
    sqlx::query(
        "INSERT INTO page_legal_versions(page_id,locale,version,content) VALUES ($1,'pl','staff-v1',$2)",
    )
    .bind(history)
    .bind(&snapshot)
    .execute(&pool)
    .await?;

    for installed in [1, 0, 0] {
        assert_eq!(legal::install(&pool, Some("testing")).await?, installed);
        let editions: Vec<(String, String, String, bool)> = sqlx::query_as(
            "SELECT locale,title,body,published_at IS NULL FROM editorial_pages
             WHERE page_id IN ($1,$2)",
        )
        .bind(draft)
        .bind(history)
        .fetch_all(&pool)
        .await?;
        assert_eq!(
            editions,
            [(
                "en".to_owned(),
                "Staff draft".to_owned(),
                "Staff draft body".to_owned(),
                true
            )]
        );
        let versions: Vec<(Uuid, String, String, serde_json::Value)> = sqlx::query_as(
            "SELECT page_id,locale,version,content FROM page_legal_versions WHERE page_id IN ($1,$2)",
        )
        .bind(draft)
        .bind(history)
        .fetch_all(&pool)
        .await?;
        assert_eq!(
            versions,
            [(
                history,
                "pl".to_owned(),
                "staff-v1".to_owned(),
                snapshot.clone()
            )]
        );
        let audited: Vec<String> = sqlx::query_scalar(
            "SELECT target FROM audit_log WHERE action='cms.legal.defaults_installed'",
        )
        .fetch_all(&pool)
        .await?;
        assert_eq!(audited, ["cookie-policy"]);
    }
    drop_pages_schema(root, pool, &schema).await?;
    Ok(())
}
#[tokio::test]
async fn postgres_pages_publication_and_legal_history() -> Result<(), Box<dyn std::error::Error>> {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let started = std::time::Instant::now();
    let Some((root, pool, schema)) = pages_database().await? else {
        return Ok(());
    };
    let slug = format!("page-{}", Uuid::now_v7());
    let mut ctx = oteryn_admin::rbac::CheckContext {
        account: Uuid::now_v7(),
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: None,
    };
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='content_editor'").bind(ctx.account).execute(&pool).await?;
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'editor-test-password','active','en',now())")
        .bind(ctx.account).bind(format!("{}@example.invalid",ctx.account)).execute(&pool).await?;
    ctx.session_proof = Some(crate::test_staff::proof(&pool, ctx.account).await?);
    let auth = oteryn_admin::rbac::MutationAuthorization::new(std::sync::Arc::new(
        oteryn_admin::rbac::Authorizer::new(
            pool.clone(),
            oteryn_admin::web::PortalIdentity::configured(pool.clone()),
        ),
    ));
    let mut form = PageForm {
        reason: "Review page change".into(),
        title: "Safe title".into(),
        body: "# Hello\n<script>alert(1)</script>".into(),
        published_at: "2020-01-01T00:00:00Z".into(),
        action: "save".into(),
        ..Default::default()
    };
    let missing = format!("missing-{slug}");
    let mut missing_reason = form.clone();
    missing_reason.reason.clear();
    assert!(matches!(
        persist(&pool, &auth, ctx, &slug, "en", &missing_reason).await,
        Err(oteryn_admin::rbac::Error::InvalidInput)
    ));
    let delete = PageForm {
        reason: "Review page change".into(),
        action: "delete".into(),
        ..form.clone()
    };
    assert!(matches!(
        persist(&pool, &auth, ctx, &missing, "en", &delete).await,
        Err(oteryn_admin::rbac::Error::InvalidInput)
    ));
    let missing_artifacts: (bool, bool) = sqlx::query_as(
        "SELECT EXISTS(SELECT 1 FROM pages WHERE slug=$1), EXISTS(SELECT 1 FROM audit_log WHERE target=$1)",
    )
    .bind(&missing)
    .fetch_one(&pool)
    .await?;
    assert_eq!(missing_artifacts, (false, false));
    let op_pool = pool.clone();
    let op_auth = auth.clone();
    let op_slug = slug.clone();
    let op_form = form.clone();
    crate::test_staff::race_account_before_fence(&pool, ctx.account, async move {
        persist(&op_pool, &op_auth, ctx, &op_slug, "en", &op_form).await
    })
    .await
    .map_err(|e| e as Box<dyn std::error::Error>)??;
    let source_revision: i64 = sqlx::query_scalar("SELECT e.revision FROM editorial_pages e JOIN pages p ON p.id=e.page_id WHERE p.slug=$1 AND e.locale='en'").bind(&slug).fetch_one(&pool).await?;
    let mut reviewed = form.clone();
    reviewed.expected_revision = sqlx::query_scalar("SELECT e.updated_at::text FROM pages p JOIN editorial_pages e ON e.page_id=p.id WHERE p.slug=$1 AND e.locale='en'").bind(&slug).fetch_one(&pool).await?;
    persist(&pool, &auth, ctx, &slug, "en", &reviewed).await?;
    let publication: (String, String) = sqlx::query_as(
        "SELECT before->>'published_at',after->>'published_at' FROM audit_log
         WHERE action='cms.page.saved' AND target=$1 AND before <> 'null'::jsonb",
    )
    .bind(&slug)
    .fetch_one(&pool)
    .await?;
    assert_eq!(publication.0, publication.1);
    assert!(matches!(
        persist(&pool, &auth, ctx, &slug, "en", &reviewed).await,
        Err(oteryn_admin::rbac::Error::InvalidInput)
    ));
    reviewed.expected_revision = sqlx::query_scalar("SELECT e.updated_at::text FROM pages p JOIN editorial_pages e ON e.page_id=p.id WHERE p.slug=$1 AND e.locale='en'").bind(&slug).fetch_one(&pool).await?;
    reviewed.body.push_str(
        "

Updated English source",
    );
    persist(&pool, &auth, ctx, &slug, "en", &reviewed).await?;
    let mut unseen_translation = form.clone();
    unseen_translation.reviewed_source_revision = source_revision;
    assert!(matches!(
        persist(&pool, &auth, ctx, &slug, "pl", &unseen_translation).await,
        Err(oteryn_admin::rbac::Error::InvalidInput)
    ));
    let translated: i64 = sqlx::query_scalar("SELECT count(*) FROM editorial_pages e JOIN pages p ON p.id=e.page_id WHERE p.slug=$1 AND e.locale='pl'").bind(&slug).fetch_one(&pool).await?;
    assert_eq!(translated, 0);
    persist_current(&pool, &auth, ctx, &slug, "en", &form).await?;
    let app = router_with_actions(
        pool.clone(),
        PublicActions {
            login: true,
            tickets: true,
            worlds: true,
            password_reset: true,
            ..PublicActions::default()
        },
    );
    sqlx::query(
        "UPDATE editorial_pages SET published_at = NULL
         WHERE page_id IN (SELECT id FROM pages WHERE slug IN ('rules','support','report-a-bug','server-information'))",
    )
    .execute(&pool)
    .await?;
    for (lang, message) in [
        ("en", "This page has not been published yet."),
        ("pl", "Ta strona nie została jeszcze opublikowana."),
    ] {
        for path in [
            "rules",
            "legal/terms",
            "legal/privacy",
            "legal/cookies",
            "help",
            "support/report-a-bug",
            "server-information",
        ] {
            let response = app
                .clone()
                .oneshot(Request::get(format!("/{lang}/{path}")).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let html = String::from_utf8(to_bytes(response.into_body(), 100000).await?.to_vec())?;
            if matches!(path, "help" | "support/report-a-bug") {
                assert!(html.contains(&format!("href=\"/{lang}/support/tickets/create\"")));
                assert!(html.contains(&format!("href=\"/{lang}/forgot-password\"")));
            } else {
                assert!(html.contains(message));
            }
            assert!(html.contains(&format!("lang=\"{lang}\"")));
            assert!(!html.contains("Changed legal text"));
        }
    }

    // A bare slug is represented by a page with no locale content.
    sqlx::query("INSERT INTO pages(id,slug) VALUES($1,'cookie-policy')")
        .bind(Uuid::now_v7())
        .execute(&pool)
        .await?;
    assert_eq!(legal::install(&pool, Some("testing")).await?, 3);
    assert_eq!(legal::install(&pool, Some("testing")).await?, 0);
    let audited: Vec<String> = sqlx::query_scalar(
        "SELECT target FROM audit_log WHERE action='cms.legal.defaults_installed' ORDER BY target",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        audited,
        ["cookie-policy", "privacy-policy", "terms-of-service"]
    );
    for (lang, note, titles) in [
        (
            "en",
            "Draft — operator details are placeholders.",
            ["Terms of Service", "Privacy Policy", "Cookie Policy"],
        ),
        (
            "pl",
            "Wersja robocza — dane operatora są tymczasowe.",
            [
                "Regulamin Oteryn",
                "Polityka prywatności",
                "Polityka plików cookie",
            ],
        ),
    ] {
        for (path, title) in ["terms", "privacy", "cookies"].into_iter().zip(titles) {
            let response = app
                .clone()
                .oneshot(Request::get(format!("/{lang}/legal/{path}")).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let html = String::from_utf8(to_bytes(response.into_body(), 100000).await?.to_vec())?;
            assert!(html.contains(&format!("<h1>{title}</h1>")));
            assert!(html.contains(&format!("<strong>{note}</strong>")));
            assert!(html.contains("2026-11-22"));
            assert!(html.contains("0000000000"));
            assert!(!html.contains("{{operator}}"));
        }
    }

    let response = app
        .clone()
        .oneshot(Request::get(format!("/en/pages/{slug}")).body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(to_bytes(response.into_body(), 100000).await?.to_vec())?;
    std::fs::write("/tmp/t11b-public.html", &html)?;
    assert!(html.contains("<h1>Hello</h1>"));
    assert!(!html.contains("<script>"));
    assert_eq!(
        app.clone()
            .oneshot(Request::get(format!("/pl/pages/{slug}")).body(Body::empty())?)
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    persist_current(&pool, &auth, ctx, &slug, "pl", &form).await?;
    let source: i64 = sqlx::query_scalar(
        "SELECT min(id) FROM editorial_revisions WHERE kind='page' AND object_key=$1 AND locale='en'",
    )
    .bind(&slug)
    .fetch_one(&pool)
    .await?;
    let mut connection = pool.acquire().await?;
    let target = crate::revisions::Target::Page {
        slug: &slug,
        locale: "pl",
    };
    assert!(matches!(
        target.snapshot(&mut connection, source).await,
        Err(crate::revisions::Error::Missing)
    ));
    drop(connection);
    assert_eq!(
        app.clone()
            .oneshot(Request::get(format!("/pl/pages/{slug}")).body(Body::empty())?)
            .await?
            .status(),
        StatusCode::OK
    );
    let english_revision = || {
        sqlx::query_scalar::<_, i64>(
            "SELECT e.revision FROM editorial_pages e JOIN pages p ON p.id=e.page_id
             WHERE p.slug=$1 AND e.locale='en'",
        )
        .bind(&slug)
        .fetch_one(&pool)
    };
    let before = english_revision().await?;
    let mut browser_form = form.clone();
    browser_form.body = form.body.replace('\n', "\r\n");
    persist_current(&pool, &auth, ctx, &slug, "en", &browser_form).await?;
    assert_eq!(english_revision().await?, before);
    assert_eq!(
        app.clone()
            .oneshot(Request::get(format!("/pl/pages/{slug}")).body(Body::empty())?)
            .await?
            .status(),
        StatusCode::OK
    );
    // Saving the same source, or changing only publication metadata, keeps approval.
    for published in ["2020-01-01T00:00:00Z", "2020-01-02T00:00:00Z"] {
        form.published_at = published.into();
        persist_current(&pool, &auth, ctx, &slug, "en", &form).await?;
        for locale in ["en", "pl"] {
            assert_eq!(
                app.clone()
                    .oneshot(Request::get(format!("/{locale}/pages/{slug}")).body(Body::empty())?)
                    .await?
                    .status(),
                StatusCode::OK
            );
            let search = oteryn_web::search::routes(oteryn_web::search::SearchState {
                pool: pool.clone(),
                world: None,
                characters: None,
            });
            let mut req =
                Request::get(format!("/{locale}/search?q=hello&kind=pages")).body(Body::empty())?;
            req.extensions_mut().insert(axum::extract::ConnectInfo(
                "192.0.2.17:1234".parse::<std::net::SocketAddr>()?,
            ));
            let response = search.oneshot(req).await?;
            let html = String::from_utf8(to_bytes(response.into_body(), 100000).await?.to_vec())?;
            assert!(html.contains(&format!("/{locale}/pages/{slug}")));
        }
    }
    form.body = "Changed source".into();
    persist_current(&pool, &auth, ctx, &slug, "en", &form).await?;
    assert_eq!(
        app.clone()
            .oneshot(Request::get(format!("/pl/pages/{slug}")).body(Body::empty())?)
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    form.published_at = "2099-01-01T00:00:00Z".into();
    persist_current(&pool, &auth, ctx, &slug, "en", &form).await?;
    assert_eq!(
        app.clone()
            .oneshot(Request::get(format!("/en/pages/{slug}")).body(Body::empty())?)
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        app.clone()
            .oneshot(Request::get("/en/pages/rules").body(Body::empty())?)
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    form.title.clear();
    assert!(
        persist_current(&pool, &auth, ctx, &slug, "en", &form)
            .await
            .is_err()
    );
    form.title = "Delete title".into();
    form.action = "delete".into();
    persist_current(&pool, &auth, ctx, &slug, "en", &form).await?;
    let remaining:i64=sqlx::query_scalar("SELECT count(*) FROM editorial_pages e JOIN pages p ON p.id=e.page_id WHERE p.slug=$1 AND e.locale='en'").bind(&slug).fetch_one(&pool).await?;
    assert_eq!(remaining, 0);
    let (before, after): (serde_json::Value, serde_json::Value) = sqlx::query_as(
        "SELECT before,after FROM audit_log WHERE action='cms.page.deleted' AND target=$1",
    )
    .bind(&slug)
    .fetch_one(&pool)
    .await?;
    assert_eq!(before["locale"], "en");
    assert!(before.get("title").is_none() && before.get("body").is_none());
    assert_eq!(
        after,
        serde_json::json!({"locale":"en","reason":"Review page change"})
    );
    form.action = "save".into();
    form.published_at = "2020-01-01T00:00:00Z".into();
    persist_current(&pool, &auth, ctx, &slug, "en", &form).await?;
    assert_eq!(
        router(pool.clone())
            .oneshot(Request::get(format!("/pl/pages/{slug}")).body(Body::empty())?)
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    assert!(
        persist_current(&pool, &auth, ctx, "orphan-translation", "pl", &form)
            .await
            .is_err()
    );
    persist_current(&pool, &auth, ctx, "support", "en", &form).await?;
    assert_eq!(
        router(pool.clone())
            .oneshot(Request::get("/en/support").body(Body::empty())?)
            .await?
            .status(),
        StatusCode::OK
    );

    form.action = "save".into();
    form.title = "Legal title".into();
    form.body = "Legal text".into();
    form.published_at = "2020-01-01T00:00:00Z".into();
    form.legal_version = "test-v1".into();
    form.legal_effective_date = "2020-01-01".into();
    persist_current(&pool, &auth, ctx, "terms-of-service", "en", &form).await?;
    form.body = "Changed legal text".into();
    assert!(
        persist_current(&pool, &auth, ctx, "terms-of-service", "en", &form)
            .await
            .is_err()
    );
    form.legal_version = "test-v2".into();
    form.final_approved = "yes".into();
    for (locale, body) in [
        ("en", "Tax ID (NIP) **000**&#8209;000&#x2011;00‑00"),
        ("pl", "NIP 000‑000‑00‑00"),
        ("en", "KRS 0000000000"),
        ("en", "Tax ID (NIP) (000) 000-00-00"),
        ("pl", "NIP (000) 000-00-00"),
        (
            "en",
            "Service terms.\n\n![Tax ID (NIP) 000-000-00-00](/missing-image.png)",
        ),
        (
            "pl",
            "Warunki świadczenia usług.\n\n<img src='/missing-image.png' alt='NIP 000-000-00-00'>",
        ),
        ("en", "Tax ID (NIP) PL 123-456-78-03"),
        ("pl", "NIP 123-456-78-03"),
        ("en", "Operator: {{operator}}"),
        ("pl", "Dane operatora: {{operator}}"),
        ("en", "<!-- Terms draft -->"),
        ("pl", "<!-- Projekt regulaminu -->"),
        ("en", "&#xfe0f;"),
        ("pl", "&#x034f;"),
    ] {
        form.body = body.into();
        assert!(matches!(
            persist_current(&pool, &auth, ctx, "terms-of-service", locale, &form).await,
            Err(oteryn_admin::rbac::Error::InvalidInput)
        ));
    }
    form.body = "Changed legal text. Tax ID (NIP) 123-456-78-02".into();
    persist_current(&pool, &auth, ctx, "terms-of-service", "en", &form).await?;
    form.final_approved.clear();
    persist_current(&pool, &auth, ctx, "terms-of-service", "en", &form).await?;
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT content @> '{\"final_approved\":true}'::jsonb
         FROM page_legal_versions WHERE locale='en' AND version='test-v2'",
        )
        .fetch_one(&pool)
        .await?
    );
    let versions: i64 = sqlx::query_scalar("SELECT count(*) FROM page_legal_versions")
        .fetch_one(&pool)
        .await?;
    assert_eq!(versions, 8);
    let audited_approvals: Vec<bool> = sqlx::query_scalar(
        "SELECT (after->>'final_approved')::boolean FROM audit_log
         WHERE action='cms.page.saved' AND target='terms-of-service'
           AND after->>'locale'='en' AND after->>'legal_version'='test-v2'",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(audited_approvals, [true, true]);
    assert_eq!(legal::install(&pool, Some("testing")).await?, 0);
    let edited: String = sqlx::query_scalar(
        "SELECT e.body FROM editorial_pages e JOIN pages p ON p.id=e.page_id
         WHERE p.slug='terms-of-service' AND e.locale='en'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(edited, form.body);
    form.body.push_str(" Another change.");
    assert!(matches!(
        persist_current(&pool, &auth, ctx, "terms-of-service", "en", &form).await,
        Err(oteryn_admin::rbac::Error::InvalidInput)
    ));
    form.body = edited;
    form.legal_version = "test-v3".into();
    persist_current(&pool, &auth, ctx, "terms-of-service", "en", &form).await?;
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "SELECT content @> '{\"final_approved\":true}'::jsonb
             FROM page_legal_versions WHERE locale='en' AND version='test-v3'",
        )
        .fetch_one(&pool)
        .await?
    );
    // An edition saved before CRLF normalization stays saveable unchanged and is not rewritten.
    form.legal_version = "test-v4".into();
    form.body = format!("{}\r\nSecond line.", form.body);
    let legacy = serde_json::json!({"title":form.title,"body":form.body,"effective":form.legal_effective_date});
    sqlx::query("INSERT INTO page_legal_versions(page_id,locale,version,content) SELECT id,'en','test-v4',$1 FROM pages WHERE slug='terms-of-service'")
        .bind(&legacy)
        .execute(&pool)
        .await?;
    persist_current(&pool, &auth, ctx, "terms-of-service", "en", &form).await?;
    let snapshot: serde_json::Value = sqlx::query_scalar(
        "SELECT content FROM page_legal_versions WHERE locale='en' AND version='test-v4'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(snapshot, legacy);
    let live: String = sqlx::query_scalar(
        "SELECT e.body FROM editorial_pages e JOIN pages p ON p.id=e.page_id WHERE p.slug='terms-of-service' AND e.locale='en'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(live, form.body);
    use oteryn_admin::web::PanelConfig;
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(ctx.account)
        .execute(&pool)
        .await?;
    let identity = Identity(ctx.account);
    let staff = staff_router(
        pool.clone(),
        PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        identity.clone(),
        oteryn_admin::web::PortalIdentity::configured(pool.clone()),
    );
    let response = staff
        .clone()
        .oneshot(
            Request::get("/admin/pages/new-page/en")
                .header("host", "staff.test")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='content_editor'").bind(ctx.account).execute(&pool).await?;
    let response = staff
        .clone()
        .oneshot(
            Request::get("/admin/pages/new-page/en")
                .header("host", "staff.test")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response
        .headers()
        .get(header::SET_COOKIE)
        .ok_or("missing cookie")?
        .to_str()?
        .split(';')
        .next()
        .ok_or("invalid cookie")?
        .to_owned();
    let html = String::from_utf8(to_bytes(response.into_body(), 100000).await?.to_vec())?;
    std::fs::write("/tmp/t11b-editor.html", &html)?;
    assert!(html.contains("for=\"body\""));
    let token = html
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .ok_or("missing token")?
        .split('"')
        .next()
        .ok_or("invalid token")?;
    crate::test_staff::browser(&pool, ctx.account, &cookie).await?;
    for (locale, field, status, message) in [
        (
            "en",
            "published_at=text",
            StatusCode::BAD_REQUEST,
            "Check the request and try again.",
        ),
        (
            "pl",
            "reviewed_source_revision=text",
            StatusCode::UNPROCESSABLE_ENTITY,
            "Niektóre informacje nie zostały zaakceptowane. Sprawdź dane i spróbuj ponownie.",
        ),
    ] {
        let response = staff
            .clone()
            .oneshot(
                Request::post(format!("/admin/pages/malformed-page/{locale}"))
                    .header("host", "staff.test")
                    .header(header::COOKIE, &cookie)
                    .header(header::ORIGIN, "https://staff.test")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(format!(
                        "_csrf={token}&reason=Review+page+change&title=Hello&body=Content&action=save&{field}"
                    )))?,
            )
            .await?;
        assert_eq!(response.status(), status);
        assert_eq!(
            to_bytes(response.into_body(), 256).await?.as_ref(),
            message.as_bytes()
        );
    }
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM pages WHERE slug='malformed-page')"
        )
        .fetch_one(&pool)
        .await?
    );
    for (csrf, status) in [
        ("bad", StatusCode::FORBIDDEN),
        (token, StatusCode::SEE_OTHER),
    ] {
        let response = staff
            .clone()
            .oneshot(
                Request::post("/admin/pages/new-page/en")
                    .header("host", "staff.test")
                    .header(header::COOKIE, &cookie)
                    .header(header::ORIGIN, "https://staff.test")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(format!(
                        "_csrf={csrf}&reason=Review+page+change&title=Hello&body=Content&action=save"
                    )))?,
            )
            .await?;
        assert_eq!(response.status(), status);
    }
    let english = browser_page_hidden(staff.clone(), &cookie, "en").await?;
    let revision = page_hidden(&english, "expected_revision")?;
    assert_eq!(
        browser_page_submit(
            staff.clone(),
            &cookie,
            token,
            "en",
            &revision,
            "0",
            "English one"
        )
        .await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        browser_page_submit(
            staff.clone(),
            &cookie,
            token,
            "en",
            &revision,
            "0",
            "Stale English"
        )
        .await?,
        StatusCode::CONFLICT
    );
    let polish = browser_page_hidden(staff.clone(), &cookie, "pl").await?;
    let reviewed_source = page_hidden(&polish, "reviewed_source_revision")?;
    let translation_revision = page_hidden(&polish, "expected_revision")?;
    let english = browser_page_hidden(staff.clone(), &cookie, "en").await?;
    let revision = page_hidden(&english, "expected_revision")?;
    assert_eq!(
        browser_page_submit(
            staff.clone(),
            &cookie,
            token,
            "en",
            &revision,
            "0",
            "English two"
        )
        .await?,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        browser_page_submit(
            staff.clone(),
            &cookie,
            token,
            "pl",
            &translation_revision,
            &reviewed_source,
            "Polska strona"
        )
        .await?,
        StatusCode::CONFLICT
    );
    assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM editorial_pages e JOIN pages p ON p.id=e.page_id WHERE p.slug='new-page' AND e.locale='pl'").fetch_one(&pool).await?,0);
    assert_eq!(
        app.clone()
            .oneshot(Request::get("/pl/pages/new-page").body(Body::empty())?)
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    let polish = browser_page_hidden(staff.clone(), &cookie, "pl").await?;
    assert_eq!(
        browser_page_submit(
            staff.clone(),
            &cookie,
            token,
            "pl",
            &page_hidden(&polish, "expected_revision")?,
            &page_hidden(&polish, "reviewed_source_revision")?,
            "Polska strona",
        )
        .await?,
        StatusCode::SEE_OTHER
    );
    let delete = async |locale: &str, version: &str| {
        let version = version.replace('+', "%2B").replace(' ', "%20");
        Ok::<_, Box<dyn std::error::Error>>(staff.clone().oneshot(
            Request::post(format!("/admin/pages/new-page/{locale}"))
                .header("host", "staff.test")
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, "https://staff.test")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "_csrf={token}&reason=Review+page+change&expected_revision={version}&reviewed_source_revision=0&title=Title&body=Content&action=delete"
                )))?,
        ).await?.status())
    };
    let english = browser_page_hidden(staff.clone(), &cookie, "en").await?;
    assert_eq!(
        delete("en", &page_hidden(&english, "expected_revision")?).await?,
        StatusCode::SEE_OTHER
    );
    let orphan = browser_page_hidden(staff.clone(), &cookie, "pl").await?;
    let orphan_revision = page_hidden(&orphan, "expected_revision")?;
    assert!(!orphan_revision.is_empty());
    assert_eq!(page_hidden(&orphan, "reviewed_source_revision")?, "0");
    assert_eq!(delete("pl", "stale").await?, StatusCode::CONFLICT);
    assert_eq!(
        browser_page_submit(
            staff.clone(),
            &cookie,
            token,
            "pl",
            &orphan_revision,
            "0",
            "Orphan save"
        )
        .await?,
        StatusCode::CONFLICT
    );
    assert_eq!(delete("pl", &orphan_revision).await?, StatusCode::SEE_OTHER);
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM editorial_pages e JOIN pages p ON p.id=e.page_id WHERE p.slug='new-page'").fetch_one(&pool).await?;
    assert_eq!(remaining, 0);
    drop_pages_schema(root, pool, &schema).await?;
    eprintln!(
        "postgres_pages_publication_and_legal_history duration: {:?}",
        started.elapsed()
    );
    Ok(())
}
#[tokio::test]
async fn staff_off_and_wrong_host_refuse() -> Result<(), Box<dyn std::error::Error>> {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    use oteryn_admin::web::{PanelConfig, PendingAuthentication};
    let pool = oteryn_db::lazy_pool("postgres://portal@127.0.0.1:1/unreachable")?;
    for config in [
        PanelConfig::default(),
        PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
    ] {
        let app = staff_router(
            pool.clone(),
            config,
            PendingAuthentication,
            PendingAuthentication,
        );
        assert_eq!(
            app.oneshot(
                Request::get("/admin/pages")
                    .header("host", "public.test")
                    .body(Body::empty())?
            )
            .await?
            .status(),
            StatusCode::NOT_FOUND
        );
    }
    Ok(())
}

#[derive(Clone)]
struct Identity(Uuid);
impl oteryn_admin::web::StaffSession for Identity {
    async fn resolve(
        &self,
        _: &oteryn_web::session::BrowserSession,
    ) -> Option<oteryn_admin::web::StaffIdentity> {
        Some(oteryn_admin::web::StaffIdentity {
            account: self.0,
            mfa_satisfied: true,
        })
    }
}
impl oteryn_admin::rbac::AccountStateReader for Identity {
    // Synthetic session authority for this fixture; production denies missing proofs.
    async fn authenticated_in(
        &self,
        connection: &mut sqlx::PgConnection,
        context: oteryn_admin::rbac::CheckContext,
    ) -> std::result::Result<bool, oteryn_admin::rbac::AccountStateUnavailable> {
        if let Some(proof) = context.session_proof {
            oteryn_admin::rbac::durable_session_in(connection, context.account, proof).await
        } else {
            Ok(!context.require_staff_mfa || context.mfa_verified)
        }
    }

    async fn state(
        &self,
        _: Uuid,
    ) -> Result<oteryn_admin::rbac::AccountState, oteryn_admin::rbac::AccountStateUnavailable> {
        Ok(oteryn_admin::rbac::AccountState::Active)
    }
}

async fn persist_current(
    pool: &PgPool,
    auth: &oteryn_admin::rbac::MutationAuthorization,
    context: oteryn_admin::rbac::CheckContext,
    slug: &str,
    locale: &str,
    form: &PageForm,
) -> Result<(), oteryn_admin::rbac::Error> {
    // Model reopening the editor before each independent lifecycle action.
    let mut form = form.clone();
    form.expected_revision = sqlx::query_scalar("SELECT e.updated_at::text FROM pages p JOIN editorial_pages e ON e.page_id=p.id WHERE p.slug=$1 AND e.locale=$2")
        .bind(slug).bind(locale).fetch_optional(pool).await?.unwrap_or_default();
    form.reviewed_source_revision = sqlx::query_scalar("SELECT e.revision FROM pages p JOIN editorial_pages e ON e.page_id=p.id WHERE p.slug=$1 AND e.locale='en'")
        .bind(slug).fetch_optional(pool).await?.unwrap_or(0);
    persist(pool, auth, context, slug, locale, &form).await
}

async fn browser_page_hidden(
    app: Router,
    cookie: &str,
    locale: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let response = app
        .oneshot(
            Request::get(format!("/admin/pages/new-page/{locale}"))
                .header("host", "staff.test")
                .header("cookie", cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    Ok(String::from_utf8(
        to_bytes(response.into_body(), 200000).await?.to_vec(),
    )?)
}
fn page_hidden(html: &str, name: &str) -> Result<String, Box<dyn std::error::Error>> {
    Ok(html
        .split(&format!("name=\"{name}\" value=\""))
        .nth(1)
        .and_then(|s| s.split('"').next())
        .ok_or("missing form revision")?
        .to_owned())
}
async fn browser_page_submit(
    app: Router,
    cookie: &str,
    csrf: &str,
    locale: &str,
    version: &str,
    source: &str,
    title: &str,
) -> Result<StatusCode, Box<dyn std::error::Error>> {
    let version = version.replace('+', "%2B").replace(' ', "%20");
    Ok(app.oneshot(Request::post(format!("/admin/pages/new-page/{locale}")).header("host","staff.test").header("origin","https://staff.test").header("cookie",cookie).header("content-type","application/x-www-form-urlencoded")
        .body(Body::from(format!("_csrf={csrf}&reason=Review+page+change&expected_revision={version}&reviewed_source_revision={source}&title={title}&body={title}&action=save&published_at=2020-01-01T00:00:00Z")))?).await?.status())
}

async fn legal_operator(pool: &PgPool, role: &str) -> Result<Uuid, sqlx::Error> {
    let actor = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at)
         VALUES($1,$2,'editor-test-password','active','en',now())",
    )
    .bind(actor)
    .bind(format!("{actor}@example.invalid"))
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key=$2",
    )
    .bind(actor)
    .bind(role)
    .execute(pool)
    .await?;
    Ok(actor)
}

fn legal_edition(slug: &str, locale: &str, version: &str) -> LegalEdition {
    LegalEdition {
        reason: "Publish approved legal fixture".into(),
        slug: slug.into(),
        locale: locale.into(),
        title: if locale == "en" {
            "Legal edition"
        } else {
            "Dokument prawny"
        }
        .into(),
        body: if locale == "en" {
            "Published service documents."
        } else {
            "Opublikowane dokumenty serwisu."
        }
        .into(),
        version: version.into(),
        effective: "2026-11-23".into(),
    }
}

#[tokio::test]
async fn staff_pages_only_links_to_a_populated_next_page() -> Result<(), Box<dyn std::error::Error>>
{
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = pages_database().await?.ok_or("PostgreSQL required")?;
    let actor = legal_operator(&pool, "content_editor").await?;
    // This fixture exercises the boundary between exactly 500 and 501 editions.
    sqlx::query("DELETE FROM editorial_pages")
        .execute(&pool)
        .await?;
    sqlx::query(
        "WITH seeded AS (
             INSERT INTO pages(id,slug)
             SELECT uuidv7(),'page-' || lpad(n::text,3,'0') FROM generate_series(1,500) n
             RETURNING id
         )
         INSERT INTO editorial_pages(page_id,locale,title,body)
         SELECT id,'en','Page','Test page.' FROM seeded",
    )
    .execute(&pool)
    .await?;
    let app = staff_router(
        pool.clone(),
        oteryn_admin::web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Identity(actor),
        oteryn_admin::web::PortalIdentity::configured(pool.clone()),
    );
    let load = |uri: &'static str, lang: &'static str| {
        let app = app.clone();
        async move {
            let response = app
                .oneshot(
                    Request::get(uri)
                        .header("host", "staff.test")
                        .header("accept-language", lang)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let body = to_bytes(response.into_body(), 100_000).await?;
            Ok::<_, Box<dyn std::error::Error>>(String::from_utf8(body.to_vec())?)
        }
    };
    let first = load("/admin/pages", "en").await?;
    assert!(first.contains("/admin/pages/page-500/en"));
    assert!(!first.contains("href=\"?page=1\""));

    sqlx::query(
        "WITH seeded AS (
             INSERT INTO pages(id,slug) VALUES(uuidv7(),'page-501') RETURNING id
         )
         INSERT INTO editorial_pages(page_id,locale,title,body)
         SELECT id,'en','Page','Test page.' FROM seeded",
    )
    .execute(&pool)
    .await?;
    for (lang, label) in [("en", "Next page"), ("pl", "Następna strona")] {
        let first = load("/admin/pages", lang).await?;
        assert!(first.contains(&format!("href=\"?page=1\">{label}</a>")));
        assert!(!first.contains("/admin/pages/page-501/en"));
        let second = load("/admin/pages?page=1", lang).await?;
        assert!(second.contains("/admin/pages/page-501/en"));
        assert!(!second.contains("href=\"?page=2\""));
    }
    drop_pages_schema(root, pool, &schema).await?;
    Ok(())
}

#[tokio::test]
async fn operator_publishes_bilingual_signup_editions() -> Result<(), Box<dyn std::error::Error>> {
    use oteryn_identity::{
        consents::{PLACEHOLDER_LEGAL_VERSION, SignupEditionIssue},
        register::{Registration, register, validate},
    };

    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = pages_database().await?.ok_or("PostgreSQL required")?;
    let actor = legal_operator(&pool, "content_editor").await?;
    let terms = "terms-test-edition";
    let privacy = "privacy-test-edition";
    let consents = ConsentConfig::published(terms.into(), privacy.into(), false);
    let report = consents.live_readiness(&pool).await?;
    assert_eq!(report.len(), 4);
    assert!(
        report
            .iter()
            .all(|row| row.issue == Some(SignupEditionIssue::Unpublished))
    );

    legal::install(&pool, Some("testing")).await?;
    let preview = ConsentConfig::published(
        PLACEHOLDER_LEGAL_VERSION.into(),
        PLACEHOLDER_LEGAL_VERSION.into(),
        true,
    );
    assert!(
        preview
            .live_readiness(&pool)
            .await?
            .iter()
            .all(|row| row.issue == Some(SignupEditionIssue::Placeholder))
    );
    let live_drafts = ConsentConfig::published(
        PLACEHOLDER_LEGAL_VERSION.into(),
        PLACEHOLDER_LEGAL_VERSION.into(),
        false,
    );
    for locale in ["en", "pl"] {
        preview.check_publication(&pool, locale).await?;
        assert!(live_drafts.check_publication(&pool, locale).await.is_err());
    }

    for (slug, version) in [("terms-of-service", terms), ("privacy-policy", privacy)] {
        publish_legal_edition(&pool, actor, legal_edition(slug, "en", version)).await?;
    }
    let report = consents.live_readiness(&pool).await?;
    for row in &report {
        let issue = (row.locale == "pl").then_some(SignupEditionIssue::StaleTranslation);
        assert_eq!(row.issue, issue);
    }
    assert!(consents.check_publication(&pool, "en").await.is_err());

    for (slug, version) in [("terms-of-service", terms), ("privacy-policy", privacy)] {
        publish_legal_edition(&pool, actor, legal_edition(slug, "pl", version)).await?;
    }
    assert!(
        consents
            .live_readiness(&pool)
            .await?
            .iter()
            .all(|row| row.issue.is_none()
                && row.edition_version.as_ref() == Some(&row.expected_version))
    );
    for locale in ["en", "pl"] {
        for (kind, version) in [("terms", terms), ("privacy", privacy)] {
            let response = router(pool.clone())
                .oneshot(Request::get(format!("/{locale}/legal/{kind}")).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let body = to_bytes(response.into_body(), 100_000).await?;
            assert!(std::str::from_utf8(&body)?.contains(&format!("{version} 2026-11-23")));
        }
    }

    let forbidden = legal_operator(&pool, "moderator").await?;
    for (operator, status) in [(actor, StatusCode::OK), (forbidden, StatusCode::FORBIDDEN)] {
        let list = staff_router(
            pool.clone(),
            oteryn_admin::web::PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            Identity(operator),
            oteryn_admin::web::PortalIdentity::configured(pool.clone()),
        )
        .layer(axum::Extension(consents.clone()));
        let response = list
            .oneshot(
                Request::get("/admin/pages")
                    .header("host", "staff.test")
                    .header("accept-language", "en")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), status);
        let body = to_bytes(response.into_body(), 300_000).await?;
        let body = std::str::from_utf8(&body)?;
        let ready = "All four editions are ready for live signup.";
        assert_eq!(body.contains(ready), status == StatusCode::OK);
    }

    let wrong_config = ConsentConfig::published("old-terms".into(), privacy.into(), false);
    assert!(
        wrong_config
            .live_readiness(&pool)
            .await?
            .iter()
            .filter(|row| row.slug == "terms-of-service")
            .all(|row| row.issue == Some(SignupEditionIssue::VersionMismatch))
    );
    assert!(wrong_config.check_publication(&pool, "pl").await.is_err());

    let signup = || Registration {
        email: "legal-signup@example.invalid".into(),
        password: "long-test-password99".into(),
        password_confirmation: "long-test-password99".into(),
        terms: Some(terms.into()),
        privacy: Some(privacy.into()),
    };
    let bad_input = Registration {
        privacy: Some("previous-privacy".into()),
        ..signup()
    };
    assert_eq!(
        validate(&bad_input, &consents),
        [("privacy", "register-consent-error")]
    );
    assert!(
        register(&pool, bad_input, &consents, "pl", None)
            .await
            .is_err()
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM account_consents")
            .fetch_one(&pool)
            .await?,
        0
    );

    sqlx::query("UPDATE registration_abuse_policy SET enabled=true")
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO registration_password_ranges(prefix,suffixes,expires_at,complete,complete_xact) VALUES('AE9F0',ARRAY[]::text[],now()+interval '1 hour',true,pg_current_xact_id())")
        .execute(&pool)
        .await?;
    let account = register(&pool, signup(), &consents, "pl", None)
        .await?
        .ok_or("account missing")?;
    let accepted: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT c.document_kind,c.document_version,v.locale FROM account_consents c
         JOIN page_legal_versions v
         ON (v.page_id,v.locale,v.version)=(c.legal_page_id,c.legal_locale,c.document_version)
         WHERE c.account_id=$1 ORDER BY c.document_kind",
    )
    .bind(account)
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        accepted,
        [
            ("privacy".into(), privacy.into(), "pl".into()),
            ("terms".into(), terms.into(), "pl".into())
        ]
    );
    drop_pages_schema(root, pool, &schema).await?;
    Ok(())
}

#[tokio::test]
async fn operator_republishes_identical_crlf_edition() -> Result<(), Box<dyn std::error::Error>> {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = pages_database().await?.ok_or("PostgreSQL required")?;
    let actor = legal_operator(&pool, "content_editor").await?;
    let edition = || {
        let mut edition = legal_edition("terms-of-service", "en", "terms-crlf-edition");
        edition.body = "First line.\r\nSecond line.".into();
        edition
    };
    publish_legal_edition(&pool, actor, edition()).await?;
    publish_legal_edition(&pool, actor, edition()).await?;
    let (live, snapshot): (String, serde_json::Value) = sqlx::query_as(
        "SELECT e.body,v.content FROM editorial_pages e JOIN pages p ON p.id=e.page_id
         JOIN page_legal_versions v ON v.page_id=e.page_id AND v.locale=e.locale AND v.version=e.legal_version
         WHERE p.slug='terms-of-service' AND e.locale='en'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(live, "First line.\r\nSecond line.");
    assert_eq!(snapshot["body"], live);
    drop_pages_schema(root, pool, &schema).await?;
    Ok(())
}

#[tokio::test]
async fn operator_refuses_polish_before_english() -> Result<(), Box<dyn std::error::Error>> {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = pages_database().await?.ok_or("PostgreSQL required")?;
    let actor = legal_operator(&pool, "content_editor").await?;
    let edition = legal_edition("terms-of-service", "pl", "terms-test-edition");
    assert!(matches!(
        publish_legal_edition(&pool, actor, edition).await,
        Err(SaveError::MissingSource)
    ));
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM pages WHERE slug IN ('terms-of-service','privacy-policy','cookie-policy')",
        )
            .fetch_one(&pool)
            .await?,
        0
    );
    drop_pages_schema(root, pool, &schema).await?;
    Ok(())
}

#[tokio::test]
async fn operator_refuses_placeholder_text() -> Result<(), Box<dyn std::error::Error>> {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = pages_database().await?.ok_or("PostgreSQL required")?;
    let actor = legal_operator(&pool, "content_editor").await?;
    for body in [
        "Operator: {{operator}}",
        "Legal text.\n\n<!-- {{operator}} -->",
        "Tax ID (NIP) 000-000-00-00",
    ] {
        let mut edition = legal_edition("terms-of-service", "en", "terms-test-edition");
        edition.body = body.into();
        assert!(matches!(
            publish_legal_edition(&pool, actor, edition).await,
            Err(SaveError::InvalidForm)
        ));
    }
    drop_pages_schema(root, pool, &schema).await?;
    Ok(())
}

#[tokio::test]
async fn operator_requires_an_account_and_both_grants() -> Result<(), Box<dyn std::error::Error>> {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = pages_database().await?.ok_or("PostgreSQL required")?;
    let without_pages = legal_operator(&pool, "moderator").await?;
    sqlx::query("INSERT INTO roles(key) VALUES('test_page_only')")
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO role_permissions(role_id,permission) SELECT id,'cms.pages.manage' FROM roles WHERE key='test_page_only'")
        .execute(&pool).await?;
    let without_access = legal_operator(&pool, "test_page_only").await?;
    for actor in [without_pages, without_access, Uuid::now_v7()] {
        let edition = legal_edition("terms-of-service", "en", "terms-test-edition");
        assert!(matches!(
            publish_legal_edition(&pool, actor, edition).await,
            Err(SaveError::Authorization(Error::Denied))
        ));
    }
    drop_pages_schema(root, pool, &schema).await?;
    Ok(())
}

#[tokio::test]
async fn operator_cannot_rewrite_an_immutable_edition() -> Result<(), Box<dyn std::error::Error>> {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = pages_database().await?.ok_or("PostgreSQL required")?;
    let actor = legal_operator(&pool, "content_editor").await?;
    let version = "terms-test-edition";
    let edition = legal_edition("terms-of-service", "en", version);
    let original_body = edition.body.clone();
    publish_legal_edition(&pool, actor, edition).await?;
    let mut changed = legal_edition("terms-of-service", "en", version);
    changed.body.push_str(" Revised text.");
    assert!(matches!(
        publish_legal_edition(&pool, actor, changed).await,
        Err(SaveError::ImmutableVersion)
    ));
    let (body, snapshot): (String, String) = sqlx::query_as(
        "SELECT e.body, v.content->>'body' FROM editorial_pages e JOIN page_legal_versions v
         ON v.page_id=e.page_id AND v.locale=e.locale AND v.version=e.legal_version",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(body, original_body);
    assert_eq!(snapshot, original_body);
    drop_pages_schema(root, pool, &schema).await?;
    Ok(())
}

#[tokio::test]
async fn operator_save_audits_actor_and_publication_time() -> Result<(), Box<dyn std::error::Error>>
{
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = pages_database().await?.ok_or("PostgreSQL required")?;
    let actor = legal_operator(&pool, "content_editor").await?;
    let edition = legal_edition("cookie-policy", "en", "cookies-test-edition");
    publish_legal_edition(&pool, actor, edition).await?;
    let audit: (Option<Uuid>, bool, bool) = sqlx::query_as(
        "SELECT a.actor, a.after @> '{\"locale\":\"en\",\"final_approved\":true,\"reason\":\"Publish approved legal fixture\"}'::jsonb,
                e.published_at = a.created_at AND e.published_at = (a.after->>'published_at')::timestamptz
         FROM audit_log a JOIN pages p ON p.slug=a.target JOIN editorial_pages e ON e.page_id=p.id
         WHERE a.action='cms.page.saved' AND a.target='cookie-policy'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(audit, (Some(actor), true, true));
    drop_pages_schema(root, pool, &schema).await?;
    Ok(())
}

#[tokio::test]
async fn paired_page_window_requires_current_editions_and_editor_permission()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = pages_database().await?.ok_or("test database required")?;
    let editor = legal_operator(&pool, "content_editor").await?;
    let reader = legal_operator(&pool, "security_admin").await?;
    let context = |account| oteryn_admin::rbac::CheckContext {
        require_staff_mfa: false,
        ..oteryn_admin::rbac::CheckContext::new(account)
    };
    let auth = oteryn_admin::rbac::MutationAuthorization::new(std::sync::Arc::new(
        oteryn_admin::rbac::Authorizer::new(pool.clone(), Identity(editor)),
    ));
    let slug = "scheduled-launch";
    let draft = PageForm {
        reason: "Review page change".into(),
        title: "Launch".into(),
        body: "Launch information".into(),
        action: "save".into(),
        ..PageForm::default()
    };
    persist_current(&pool, &auth, context(editor), slug, "en", &draft).await?;
    let revision = || async {
        sqlx::query_as::<_, (String, String)>(
            "SELECT en.updated_at::text,coalesce(pl.updated_at::text,'')
             FROM pages p JOIN editorial_pages en ON en.page_id=p.id AND en.locale='en'
             LEFT JOIN editorial_pages pl ON pl.page_id=p.id AND pl.locale='pl'
             WHERE p.slug=$1",
        )
        .bind(slug)
        .fetch_one(&pool)
        .await
    };
    let mut form = PageForm {
        reason: "Review page change".into(),
        schedule_revision: revision().await?.0,
        schedule_at: "2030-05-10T12:00:00+02:00".into(),
        schedule_until: "2030-05-10T13:00:00+02:00".into(),
        action: "schedule".into(),
        ..PageForm::default()
    };
    assert!(matches!(
        persist(&pool, &auth, context(editor), slug, "en", &form).await,
        Err(Error::InvalidInput)
    ));
    persist_current(&pool, &auth, context(editor), slug, "pl", &draft).await?;
    (form.schedule_revision, form.translation_revision) = revision().await?;
    assert!(matches!(
        persist(&pool, &auth, context(reader), slug, "en", &form).await,
        Err(Error::Denied)
    ));
    let mut reversed = form.clone();
    reversed.schedule_until = "2030-05-10T09:59:00Z".into();
    assert!(matches!(
        persist(&pool, &auth, context(editor), slug, "en", &reversed).await,
        Err(Error::InvalidInput)
    ));
    persist(&pool, &auth, context(editor), slug, "en", &form).await?;
    assert!(matches!(
        persist(&pool, &auth, context(editor), slug, "en", &form).await,
        Err(Error::InvalidInput)
    ));
    let scheduled: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM editorial_pages
         WHERE published_at='2030-05-10T10:00:00Z' AND expires_at='2030-05-10T11:00:00Z'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(scheduled, 2);
    let audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action='cms.page.scheduled' AND target=$1",
    )
    .bind(slug)
    .fetch_one(&pool)
    .await?;
    assert_eq!(audits, 1);
    drop_pages_schema(root, pool, &schema).await?;
    Ok(())
}

#[tokio::test]
async fn onboarding_actions_follow_the_mounted_features() -> Result<(), Box<dyn std::error::Error>>
{
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = pages_database().await?.ok_or("test database required")?;
    let disabled = router_with_actions(pool.clone(), PublicActions::default());
    let enabled = router_with_actions(
        pool.clone(),
        PublicActions {
            login: true,
            tickets: true,
            worlds: true,
            password_reset: true,
            ..PublicActions::default()
        },
    );
    let get = async |app: &Router, path: &str| {
        let response = app
            .clone()
            .oneshot(Request::get(path).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        Ok::<_, Box<dyn std::error::Error>>(String::from_utf8(
            to_bytes(response.into_body(), 100000).await?.to_vec(),
        )?)
    };
    for lang in ["en", "pl"] {
        for (route, action, safe) in [
            ("help", "support/tickets/create", "support/report-a-bug"),
            ("support", "support/tickets/create", "support/report-a-bug"),
            ("support/report-a-bug", "support/tickets/create", "support"),
            ("server-information", "worlds", "start"),
            ("faq/ticket-replies", "support/tickets", "faq"),
            ("start", "login", "news"),
        ] {
            let path = format!("/{lang}/{route}");
            let action = format!("href=\"/{lang}/{action}\"");
            let safe = format!("href=\"/{lang}/{safe}\"");
            let html = get(&disabled, &path).await?;
            assert!(!html.contains(&action));
            assert!(html.contains(&safe));
            assert!(get(&enabled, &path).await?.contains(&action));
        }
        let start = get(&disabled, &format!("/{lang}/start")).await?;
        assert!(!start.contains(&format!("href=\"/{lang}/register\"")));
        assert!(start.contains(&format!("href=\"/{lang}/server-information\"")));
        let server = get(&disabled, &format!("/{lang}/server-information")).await?;
        assert!(server.contains(&format!("href=\"/{lang}/news\"")));
        let account_faq = format!("/{lang}/faq/account-access");
        let account = get(&disabled, &account_faq).await?;
        assert!(!account.contains(&format!("href=\"/{lang}/forgot-password\"")));
        assert!(account.contains(&text(lang, "faq-mfa-recovery")));
        assert!(
            get(&enabled, &account_faq)
                .await?
                .contains(&text(lang, "faq-mfa-recovery"))
        );
        let tickets = get(&disabled, &format!("/{lang}/faq/ticket-replies")).await?;
        assert!(tickets.contains(&text(lang, "faq-tickets-unavailable")));
        let support = get(&disabled, &format!("/{lang}/support")).await?;
        assert!(!support.contains(&format!("/{lang}/support/tickets")));
        assert!(!support.contains(&format!("/{lang}/forgot-password")));
        assert!(!support.contains(&text(lang, "help-tickets")));
    }

    sqlx::query(
        "UPDATE editorial_pages SET published_at=NULL
                 WHERE page_id=(SELECT id FROM pages WHERE slug='support')",
    )
    .execute(&pool)
    .await?;
    for lang in ["en", "pl"] {
        let path = format!("/{lang}/help");
        let with_actions = get(&enabled, &path).await?;
        let without_actions = get(&disabled, &path).await?;
        for route in ["support/tickets/create", "forgot-password"] {
            let href = format!("href=\"/{lang}/{route}\"");
            assert!(with_actions.contains(&href));
            assert!(!without_actions.contains(&href));
        }
    }
    drop_pages_schema(root, pool, &schema).await?;
    Ok(())
}

#[tokio::test]
async fn seeded_editorial_editions_can_be_restored_as_drafts()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = pages_schema().await?.ok_or("test database required")?;
    let slug = "getting-started";
    let before_backfill = sqlx::migrate::Migrator::with_migrations(
        oteryn_db::MIGRATOR
            .iter()
            .filter(|migration| migration.version < 20261203130000)
            .cloned()
            .collect(),
    );
    before_backfill.run(&pool).await?;
    let missing: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM editorial_pages e JOIN pages p ON p.id=e.page_id
         WHERE p.slug=$1 AND e.published_at IS NOT NULL AND NOT EXISTS (
             SELECT 1 FROM editorial_revisions r WHERE r.kind='page'
             AND r.object_key=p.slug AND r.locale=e.locale
         )",
    )
    .bind(slug)
    .fetch_one(&pool)
    .await?;
    assert_eq!(missing, 2);
    oteryn_db::migrate(&pool).await?;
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
    let initial = staff
        .clone()
        .oneshot(
            Request::get(format!("/admin/pages/{slug}/en"))
                .header(header::HOST, "staff.test")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(initial.status(), StatusCode::OK);
    let cookie = initial.headers()[header::SET_COOKIE]
        .to_str()?
        .split(';')
        .next()
        .ok_or("missing cookie")?
        .to_owned();
    let html = String::from_utf8(to_bytes(initial.into_body(), 200000).await?.to_vec())?;
    let csrf = page_hidden(&html, "_csrf")?;
    crate::test_staff::browser(&pool, actor, &cookie).await?;
    let context = oteryn_admin::rbac::CheckContext {
        mfa_verified: true,
        session_proof: Some(crate::test_staff::proof(&pool, actor).await?),
        ..oteryn_admin::rbac::CheckContext::new(actor)
    };
    let auth = oteryn_admin::rbac::MutationAuthorization::new(std::sync::Arc::new(
        oteryn_admin::rbac::Authorizer::new(
            pool.clone(),
            oteryn_admin::web::PortalIdentity::configured(pool.clone()),
        ),
    ));
    let replacement = PageForm {
        reason: "Review page change".into(),
        title: "Replacement".into(),
        body: "Replacement body".into(),
        action: "save".into(),
        ..Default::default()
    };
    for locale in ["en", "pl"] {
        let current = || async {
            sqlx::query_as::<_, (String, String, String, bool)>(
                "SELECT title,body,updated_at::text,published_at IS NOT NULL
                   FROM editorial_pages WHERE page_id=(SELECT id FROM pages WHERE slug=$1) AND locale=$2",
            ).bind(slug).bind(locale).fetch_one(&pool).await
        };
        let (seed_title, seed_body, _, published) = current().await?;
        assert!(published);
        persist_current(&pool, &auth, context, slug, locale, &replacement).await?;
        let baseline: i64 = sqlx::query_scalar(
            "SELECT id FROM editorial_revisions
             WHERE kind='page' AND object_key=$1 AND locale=$2 AND baseline",
        )
        .bind(slug)
        .bind(locale)
        .fetch_one(&pool)
        .await?;
        let history = format!("/admin/pages/{slug}/{locale}/revisions");
        let picker = staff
            .clone()
            .oneshot(
                Request::get(&history)
                    .header(header::HOST, "staff.test")
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(picker.status(), StatusCode::OK);
        let restore = format!("{history}/{baseline}/restore");
        let html = String::from_utf8(to_bytes(picker.into_body(), 200000).await?.to_vec())?;
        assert!(html.contains(&format!("action=\"{restore}\"")));
        let revision = current().await?.2.replace('+', "%2B").replace(' ', "%20");
        let reviewed: i64 = sqlx::query_scalar(
            "SELECT revision FROM editorial_pages
             WHERE page_id=(SELECT id FROM pages WHERE slug=$1) AND locale='en'",
        )
        .bind(slug)
        .fetch_one(&pool)
        .await?;
        for (token, expected) in [
            ("invalid", StatusCode::FORBIDDEN),
            (csrf.as_str(), StatusCode::SEE_OTHER),
            (csrf.as_str(), StatusCode::CONFLICT),
        ] {
            let response = staff.clone().oneshot(Request::post(&restore)
                .header(header::HOST, "staff.test")
                .header(header::ORIGIN, "https://staff.test")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("_csrf={token}&reason=Review+page+change&expected_revision={revision}&reviewed_source_revision={reviewed}")))?).await?;
            assert_eq!(response.status(), expected);
        }
        let (title, body, _, published) = current().await?;
        assert_eq!((title, body), (seed_title, seed_body));
        assert!(!published);
        let restored: i64 =
            sqlx::query_scalar("SELECT count(*) FROM editorial_revisions WHERE restored_from=$1")
                .bind(baseline)
                .fetch_one(&pool)
                .await?;
        assert_eq!(restored, 1);
    }
    drop_pages_schema(root, pool, &schema).await?;
    Ok(())
}

#[tokio::test]
async fn pre_backfill_staff_edits_preserve_the_seed_snapshot()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = pages_schema().await?.ok_or("PostgreSQL required")?;
    let before_backfill = sqlx::migrate::Migrator::with_migrations(
        oteryn_db::MIGRATOR
            .iter()
            .filter(|migration| migration.version < 20261203130000)
            .cloned()
            .collect(),
    );
    before_backfill.run(&pool).await?;
    let slug = "getting-started";
    let originals: Vec<(String, serde_json::Value)> = sqlx::query_as(
        "SELECT e.locale,to_jsonb(e) FROM editorial_pages e JOIN pages p ON p.id=e.page_id
         WHERE p.slug=$1 ORDER BY e.locale",
    )
    .bind(slug)
    .fetch_all(&pool)
    .await?;
    assert_eq!(originals.len(), 2);
    let actor = legal_operator(&pool, "content_editor").await?;
    let context = oteryn_admin::rbac::CheckContext {
        mfa_verified: true,
        session_proof: Some(crate::test_staff::proof(&pool, actor).await?),
        ..oteryn_admin::rbac::CheckContext::new(actor)
    };
    let auth = oteryn_admin::rbac::MutationAuthorization::new(std::sync::Arc::new(
        oteryn_admin::rbac::Authorizer::new(
            pool.clone(),
            oteryn_admin::web::PortalIdentity::configured(pool.clone()),
        ),
    ));
    let replacement = PageForm {
        reason: "Review page change".into(),
        title: "Replacement".into(),
        body: "Replacement body".into(),
        action: "save".into(),
        ..Default::default()
    };
    for (locale, original) in &originals {
        sqlx::query(
            "INSERT INTO audit_log(actor,action,target,before,after,request_id)
             VALUES($1,'cms.page.saved',$2,$3,jsonb_build_object('locale',$4::text),uuidv7())",
        )
        .bind(actor)
        .bind(slug)
        .bind(original)
        .bind(locale)
        .execute(&pool)
        .await?;
        persist_current(&pool, &auth, context, slug, locale, &replacement).await?;
    }
    let baselines = || async {
        sqlx::query_as::<_, (String, serde_json::Value)>(
            "SELECT locale,snapshot FROM editorial_revisions
             WHERE kind='page' AND object_key=$1 AND baseline ORDER BY locale",
        )
        .bind(slug)
        .fetch_all(&pool)
        .await
    };
    oteryn_db::MIGRATOR.run_to(20261203130000, &pool).await?;
    assert!(baselines().await?.is_empty());
    oteryn_db::migrate(&pool).await?;
    assert_eq!(baselines().await?, originals);
    let app = revision_staff_router(&pool, actor, true);
    let disabled = router(pool.clone()).merge(revision_staff_router(&pool, actor, false));
    let non_editor = legal_operator(&pool, "support").await?;
    let forbidden = revision_staff_router(&pool, non_editor, true);
    for (locale, seed) in &originals {
        let editor = format!("/admin/pages/{slug}/{locale}");
        let history = format!("{editor}/revisions");
        let html = revision_get(&app, &editor, StatusCode::OK).await?;
        assert!(html.contains(&format!("href=\"{history}\"")));
        let (baseline, edited) = assert_default_revision_comparison(
            &pool,
            &app,
            slug,
            locale,
            seed["title"].as_str().ok_or("missing seed title")?,
            &replacement.title,
        )
        .await?;
        revision_get(
            &app,
            &format!("{history}?from={baseline}"),
            StatusCode::BAD_REQUEST,
        )
        .await?;
        let other_locale = if locale == "en" { "pl" } else { "en" };
        revision_get(
            &app,
            &format!("/admin/pages/{slug}/{other_locale}/revisions?from={baseline}&to={edited}"),
            StatusCode::NOT_FOUND,
        )
        .await?;
        revision_get(&forbidden, &history, StatusCode::FORBIDDEN).await?;
        revision_get(&disabled, &editor, StatusCode::NOT_FOUND).await?;
        revision_get(&disabled, &history, StatusCode::NOT_FOUND).await?;
        let public = revision_get(&disabled, &format!("/{locale}/start"), StatusCode::OK).await?;
        assert!(!public.contains(&format!("href=\"{history}\"")));

        // Force a timestamp tie across the page boundary. These rows have
        // higher IDs than the edit, but their saved_at matches the seed.
        let mut tied: Vec<i64> = sqlx::query_scalar(
            "INSERT INTO editorial_revisions(kind,object_key,locale,saved_at,snapshot)
             SELECT kind,object_key,locale,saved_at,snapshot
             FROM editorial_revisions CROSS JOIN generate_series(1, 10)
             WHERE id=$1 RETURNING id",
        )
        .bind(baseline)
        .fetch_all(&pool)
        .await?;
        tied.sort_unstable_by(|a, b| b.cmp(a));
        let cursor = format!("{history}?before={}", tied[8]);
        let latest = revision_get(&app, &history, StatusCode::OK).await?;
        assert!(latest.contains(&format!("href=\"{cursor}\"")));
        assert_revision_list(
            &latest,
            std::iter::once(edited).chain(tied[..9].iter().copied()),
        );
        let older = revision_get(&app, &cursor, StatusCode::OK).await?;
        assert_revision_list(&older, [tied[9], baseline]);
        assert!(older.contains(&format!("action=\"{history}/{baseline}/restore\"")));
        assert_eq!(page_hidden(&older, "from")?.parse::<i64>()?, baseline);
        assert_eq!(page_hidden(&older, "to")?.parse::<i64>()?, tied[9]);
        assert!(older.contains(&format!("href=\"{history}\"")));
        assert!(!older.contains("rel=\"next\""));
        let end = revision_get(
            &app,
            &format!("{history}?before={baseline}"),
            StatusCode::OK,
        )
        .await?;
        assert_revision_list(&end, []);
        let foreign_cursor =
            format!("/admin/pages/{slug}/{other_locale}/revisions?before={baseline}");
        revision_get(&app, &foreign_cursor, StatusCode::NOT_FOUND).await?;
        revision_get(
            &app,
            &format!("{history}?before={}", i64::MAX),
            StatusCode::NOT_FOUND,
        )
        .await?;
        revision_get(
            &app,
            &format!("{history}?before=0"),
            StatusCode::BAD_REQUEST,
        )
        .await?;
    }
    let still_live: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM editorial_pages e JOIN pages p ON e.page_id=p.id
         WHERE p.slug=$1 AND e.body='Replacement body'",
    )
    .bind(slug)
    .fetch_one(&pool)
    .await?;
    assert_eq!(still_live, 2);
    drop_pages_schema(root, pool, &schema).await?;
    Ok(())
}

// Older binaries recorded the full seed in the first schedule audit. Recreate
// that entry explicitly when exercising the historical backfill migrations.
async fn legacy_schedule_audit(pool: &PgPool, actor: Uuid, slug: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO audit_log(actor,action,target,before,after,request_id)
         SELECT $1,'cms.page.scheduled',p.slug,jsonb_object_agg(e.locale,to_jsonb(e)), '{}',uuidv7()
         FROM pages p JOIN editorial_pages e ON e.page_id=p.id
         WHERE p.slug=$2 GROUP BY p.slug",
    )
    .bind(actor)
    .bind(slug)
    .execute(pool)
    .await?;
    Ok(())
}

#[tokio::test]
async fn seed_baselines_recover_first_schedules_and_legacy_audits()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = pages_schema().await?.ok_or("PostgreSQL required")?;
    let before_backfill = sqlx::migrate::Migrator::with_migrations(
        oteryn_db::MIGRATOR
            .iter()
            .filter(|migration| migration.version < 20261203130000)
            .cloned()
            .collect(),
    );
    before_backfill.run(&pool).await?;
    let actor = legal_operator(&pool, "content_editor").await?;
    let context = oteryn_admin::rbac::CheckContext {
        mfa_verified: true,
        session_proof: Some(crate::test_staff::proof(&pool, actor).await?),
        ..oteryn_admin::rbac::CheckContext::new(actor)
    };
    let auth = oteryn_admin::rbac::MutationAuthorization::new(std::sync::Arc::new(
        oteryn_admin::rbac::Authorizer::new(
            pool.clone(),
            oteryn_admin::web::PortalIdentity::configured(pool.clone()),
        ),
    ));
    let snapshots = async |slug| {
        sqlx::query_as::<_, (String, serde_json::Value)>(
            "SELECT e.locale,to_jsonb(e) FROM editorial_pages e JOIN pages p ON p.id=e.page_id
             WHERE p.slug=$1 ORDER BY e.locale",
        )
        .bind(slug)
        .fetch_all(&pool)
        .await
    };

    let slug = "getting-started";
    let scheduled_seed = snapshots(slug).await?;
    legacy_schedule_audit(&pool, actor, slug).await?;
    let revisions: (String, String) = sqlx::query_as(
        "SELECT en.updated_at::text,pl.updated_at::text FROM pages p
         JOIN editorial_pages en ON en.page_id=p.id AND en.locale='en'
         JOIN editorial_pages pl ON pl.page_id=p.id AND pl.locale='pl'
         WHERE p.slug=$1",
    )
    .bind(slug)
    .fetch_one(&pool)
    .await?;
    let schedule = PageForm {
        reason: "Review page change".into(),
        action: "schedule".into(),
        schedule_revision: revisions.0,
        translation_revision: revisions.1,
        schedule_at: "2099-05-10T12:00:00Z".into(),
        schedule_until: "2099-05-10T13:00:00Z".into(),
        ..PageForm::default()
    };
    persist(&pool, &auth, context, slug, "en", &schedule).await?;
    let rescheduled = snapshots(slug).await?;
    assert_ne!(rescheduled, scheduled_seed);

    // Integration 19's before-images use mixed timestamp representations and omit the
    // entire after-image on delete. Install those audit shapes before applying the backfills.
    let mut legacy_seed = Vec::new();
    for (locale, action, after) in [
        ("en", "saved", serde_json::json!({"locale":"en"})),
        ("pl", "deleted", serde_json::Value::Null),
    ] {
        let snapshot: serde_json::Value = sqlx::query_scalar(
            "INSERT INTO audit_log(actor,action,target,before,after,request_id)
             SELECT $1,$2,p.slug,
                    jsonb_set(to_jsonb(e),'{published_at}',
                              to_jsonb(to_char(e.published_at AT TIME ZONE 'UTC',
                                               'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"'))),
                    $3,uuidv7()
             FROM pages p JOIN editorial_pages e ON e.page_id=p.id
             WHERE p.slug='support' AND e.locale=$4
             RETURNING before",
        )
        .bind(actor)
        .bind(format!("cms.page.{action}"))
        .bind(after)
        .bind(locale)
        .fetch_one(&pool)
        .await?;
        assert_ne!(snapshot["created_at"], snapshot["published_at"]);
        legacy_seed.push((locale.to_owned(), snapshot));
        if action == "saved" {
            let form = PageForm {
                reason: "Review page change".into(),
                action: "save".into(),
                title: "Replacement".into(),
                body: "Replacement body".into(),
                ..PageForm::default()
            };
            persist_current(&pool, &auth, context, "support", locale, &form).await?;
        } else {
            sqlx::query(
                "DELETE FROM editorial_pages e USING pages p
                 WHERE e.page_id=p.id AND p.slug='support' AND e.locale=$1",
            )
            .bind(locale)
            .execute(&pool)
            .await?;
        }
    }

    // A malformed first before-image must never promote a later audit to the seed.
    sqlx::query(
        "INSERT INTO audit_log(actor,action,target,before,after,request_id)
         SELECT $1,'cms.page.saved',p.slug, jsonb_set(to_jsonb(e),'{published_at}','\"invalid\"'),
                '{\"locale\":\"en\"}',uuidv7()
         FROM pages p JOIN editorial_pages e ON e.page_id=p.id
         WHERE p.slug='report-a-bug' AND e.locale='en'",
    )
    .bind(actor)
    .execute(&pool)
    .await?;
    let replacement = PageForm {
        reason: "Review page change".into(),
        action: "save".into(),
        title: "Updated bug guide".into(),
        body: "Updated bug guide body".into(),
        ..PageForm::default()
    };
    persist_current(&pool, &auth, context, "report-a-bug", "en", &replacement).await?;

    let originals = async |slug| {
        sqlx::query_as::<_, (String, serde_json::Value)>(
            "SELECT r.locale,r.snapshot FROM editorial_revisions r JOIN pages p ON r.object_key=p.slug
             WHERE p.slug=$1 AND r.kind='page' AND r.baseline AND r.saved_at=p.created_at
             ORDER BY r.locale",
        )
        .bind(slug)
        .fetch_all(&pool)
        .await
    };
    oteryn_db::MIGRATOR.run_to(20261204110000, &pool).await?;
    assert!(originals(slug).await?.is_empty());
    assert!(originals("support").await?.is_empty());
    oteryn_db::migrate(&pool).await?;
    assert_eq!(originals(slug).await?, scheduled_seed);
    assert_eq!(originals("support").await?, legacy_seed);
    assert_eq!(snapshots(slug).await?, rescheduled);
    assert!(
        originals("report-a-bug")
            .await?
            .iter()
            .all(|(locale, _)| locale != "en")
    );
    drop_pages_schema(root, pool, &schema).await?;
    Ok(())
}

fn revision_staff_router(pool: &PgPool, actor: Uuid, admin_panel: bool) -> Router {
    staff_router(
        pool.clone(),
        oteryn_admin::web::PanelConfig {
            admin_panel,
            host: "staff.test".into(),
        },
        Identity(actor),
        Identity(actor),
    )
}

async fn revision_get(
    app: &Router,
    path: &str,
    status: StatusCode,
) -> Result<String, Box<dyn std::error::Error>> {
    let response = app
        .clone()
        .oneshot(
            Request::get(path)
                .header(header::HOST, "staff.test")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), status, "{path}");
    Ok(String::from_utf8(
        to_bytes(response.into_body(), 200_000).await?.to_vec(),
    )?)
}

fn assert_revision_list(html: &str, expected: impl IntoIterator<Item = i64>) {
    let listed: Vec<_> = html
        .split("<h3>#")
        .skip(1)
        .map(|item| item.split_once(" · ").map_or(item, |(id, _)| id))
        .collect();
    let expected: Vec<_> = expected.into_iter().map(|id| id.to_string()).collect();
    assert_eq!(listed, expected);
}

async fn assert_default_revision_comparison(
    pool: &PgPool,
    app: &Router,
    slug: &str,
    locale: &str,
    original: &str,
    later: &str,
) -> Result<(i64, i64), Box<dyn std::error::Error>> {
    let (baseline, edition): (i64, i64) = sqlx::query_as(
        "SELECT original.id, edition.id FROM editorial_revisions original
         JOIN editorial_revisions edition USING (kind, object_key, locale)
         WHERE original.kind='page' AND original.object_key=$1 AND original.locale=$2
           AND original.saved_at < edition.saved_at AND original.id > edition.id
           AND original.baseline",
    )
    .bind(slug)
    .bind(locale)
    .fetch_one(pool)
    .await?;
    let history = format!("/admin/pages/{slug}/{locale}/revisions");
    let localized = app.clone().layer(axum::Extension(oteryn_ui::Chrome {
        lang: locale.into(),
        ..Default::default()
    }));
    let html = revision_get(&localized, &history, StatusCode::OK).await?;
    assert!(html.contains(&format!("<html lang=\"{locale}\">")));
    let from = page_hidden(&html, "from")?;
    let to = page_hidden(&html, "to")?;
    let compared = revision_get(
        &localized,
        &format!("{history}?from={from}&to={to}"),
        StatusCode::OK,
    )
    .await?;
    let removed = compared
        .split_once("<del>")
        .and_then(|(_, tail)| tail.split_once("</del>"))
        .ok_or("missing Before value")?
        .0;
    let added = compared
        .split_once("<ins>")
        .and_then(|(_, tail)| tail.split_once("</ins>"))
        .ok_or("missing After value")?
        .0;
    assert!(
        removed.contains(&format!("\n{original}</textarea>")),
        "{locale}: expected original in Before"
    );
    assert!(
        added.contains(&format!("\n{later}</textarea>")),
        "{locale}: expected later edition in After"
    );
    assert_eq!((from.parse()?, to.parse()?), (baseline, edition));
    assert_revision_list(&html, [edition, baseline]);
    Ok((baseline, edition))
}

#[tokio::test]
async fn unpublished_support_lists_only_mounted_actions() -> Result<(), Box<dyn std::error::Error>>
{
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = pages_database().await?.ok_or("PostgreSQL required")?;
    sqlx::query("UPDATE editorial_pages SET published_at=NULL WHERE page_id IN (SELECT id FROM pages WHERE slug IN ('support','report-a-bug'))")
        .execute(&pool).await?;
    for login in [false, true] {
        for (tickets, password_reset) in
            [(true, true), (true, false), (false, true), (false, false)]
        {
            let app = router_with_actions(
                pool.clone(),
                PublicActions {
                    login,
                    tickets,
                    worlds: false,
                    password_reset,
                    ..PublicActions::default()
                },
            );
            for lang in ["en", "pl"] {
                for path in ["help", "support", "support/report-a-bug"] {
                    let response = app
                        .clone()
                        .oneshot(Request::get(format!("/{lang}/{path}")).body(Body::empty())?)
                        .await?;
                    assert_eq!(response.status(), StatusCode::OK);
                    let html =
                        String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
                    assert_eq!(
                        html.contains(&format!("href=\"/{lang}/support/tickets/create\"")),
                        tickets && login
                    );
                    assert_eq!(
                        html.contains(&format!("href=\"/{lang}/forgot-password\"")),
                        password_reset
                    );
                    assert_eq!(
                        html.contains(&text(lang, "help-tickets-sign-in-unavailable")),
                        tickets && !login
                    );
                }
            }
        }
    }
    drop_pages_schema(root, pool, &schema).await?;
    Ok(())
}

#[tokio::test]
async fn ticket_links_follow_availability_in_both_locales() -> Result<(), Box<dyn std::error::Error>>
{
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = pages_database()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL required")?;
    for (published, expired) in [(true, false), (false, false), (false, true)] {
        if !published {
            sqlx::query(
                "UPDATE editorial_pages
                 SET published_at=CASE WHEN $1 THEN now()-interval '2 days' END,
                     expires_at=CASE WHEN $1 THEN now()-interval '1 day' END
                 WHERE page_id IN (SELECT id FROM pages WHERE slug IN ('support','report-a-bug'))",
            )
            .bind(expired)
            .execute(&pool)
            .await?;
        }
        for tickets_enabled in [false, true] {
            let app = router_with_actions(
                pool.clone(),
                PublicActions {
                    login: true,
                    tickets: tickets_enabled,
                    password_reset: true,
                    ..PublicActions::default()
                },
            );
            let mut routes = vec!["help", "support", "support/report-a-bug"];
            if published {
                routes.push("faq/ticket-replies");
            }
            for lang in ["en", "pl"] {
                for route in &routes {
                    let response = app
                        .clone()
                        .oneshot(Request::get(format!("/{lang}/{route}")).body(Body::empty())?)
                        .await?;
                    assert_eq!(response.status(), StatusCode::OK, "{lang}/{route}");
                    let html =
                        String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
                    assert_eq!(
                        html.contains(&format!(
                            "href=\"/{lang}/support/tickets{}\"",
                            if *route == "faq/ticket-replies" {
                                ""
                            } else {
                                "/create"
                            }
                        )),
                        tickets_enabled,
                        "{lang}/{route}, published={published}",
                    );
                    assert_eq!(
                        html.contains(&text(lang, "faq-tickets-unavailable")),
                        published && !tickets_enabled,
                        "{lang}/{route}, published={published}",
                    );
                    if matches!(*route, "help" | "support") || !published {
                        assert!(html.contains(&format!("href=\"/{lang}/forgot-password\"")));
                    }
                }
            }
        }
    }
    drop_pages_schema(root, pool, &schema).await?;
    Ok(())
}

#[tokio::test]
async fn support_ticket_actions_require_a_session_when_password_login_is_off()
-> Result<(), Box<dyn std::error::Error>> {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let (root, pool, schema) = pages_database().await?.ok_or("PostgreSQL required")?;
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,locale,email_verified_at)
         VALUES ('support-reader@example.invalid','test-hash','active','en',now()) RETURNING id",
    )
    .fetch_one(&pool)
    .await?;
    let token = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,
                idle_expires_at,absolute_expires_at,authorization_generation)
         SELECT sha256(convert_to($1,'UTF8')),id,$1,'test',now()+interval '1 hour',
                now()+interval '1 day',native_security_generation FROM accounts WHERE id=$2",
    )
    .bind(&token)
    .bind(account)
    .execute(&pool)
    .await?;
    let cookie = format!("{}={token}", oteryn_web::session::COOKIE_NAME);
    let app = router_with_actions(
        pool.clone(),
        PublicActions {
            tickets: true,
            password_reset: true,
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
    let check = async |lang: &str, path: &str, ticket_path: &str| {
        for signed_in in [false, true] {
            let mut request = Request::get(format!("/{lang}/{path}"));
            if signed_in {
                request = request.header(header::COOKIE, &cookie);
            }
            let response = app.clone().oneshot(request.body(Body::empty())?).await?;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
            assert_eq!(
                html.contains(&format!("href=\"/{lang}/{ticket_path}\"")),
                signed_in,
                "{lang}/{path}"
            );
            assert_eq!(
                html.contains(&text(lang, "help-tickets-sign-in-unavailable")),
                !signed_in,
                "{lang}/{path}"
            );
        }
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    for lang in ["en", "pl"] {
        for path in ["help", "support", "support/report-a-bug"] {
            check(lang, path, "support/tickets/create").await?;
        }
        for path in ["faq", "faq?topic=houses", "faq?q=house"] {
            for signed_in in [false, true] {
                let mut request = Request::get(format!("/{lang}/{path}"));
                if signed_in {
                    request = request.header(header::COOKIE, &cookie);
                }
                let response = app.clone().oneshot(request.body(Body::empty())?).await?;
                assert_eq!(response.status(), StatusCode::OK);
                let html =
                    String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
                let destination = if signed_in {
                    "support/tickets/create"
                } else {
                    "support"
                };
                assert!(
                    html.contains(&format!("href=\"/{lang}/{destination}\"")),
                    "{path}"
                );
            }
        }
        check(lang, "faq/ticket-replies", "support/tickets").await?;
    }
    sqlx::query(
        "UPDATE editorial_pages SET published_at=NULL
         WHERE page_id IN (SELECT id FROM pages WHERE slug IN ('support','report-a-bug'))",
    )
    .execute(&pool)
    .await?;
    for lang in ["en", "pl"] {
        for path in ["help", "support", "support/report-a-bug"] {
            check(lang, path, "support/tickets/create").await?;
        }
    }
    drop_pages_schema(root, pool, &schema).await?;
    Ok(())
}

#[tokio::test]
async fn legal_pages_keep_copy_around_unavailable_signup_links()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some((root, pool, schema)) = pages_database().await? else {
        return Ok(());
    };
    assert_eq!(legal::install(&pool, Some("testing")).await?, 3);
    sqlx::query(
        "UPDATE editorial_pages SET legal_version='signup-closed-v1',
         body='These terms apply once you [create an account](/' || locale || '/register).\n\n\
               - Keep your [sign-in](/' || locale || '/login) details private.\n\n\
               Closing paragraph.'
         WHERE page_id=(SELECT id FROM pages WHERE slug='terms-of-service')",
    )
    .execute(&pool)
    .await?;
    // No shell registration mount and no login: signup and sign-in are closed.
    let app = router_with_actions(pool.clone(), PublicActions::default());
    for locale in ["en", "pl"] {
        let response = app
            .clone()
            .oneshot(Request::get(format!("/{locale}/legal/terms")).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK, "{locale}");
        let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
        assert!(html.contains("These terms apply once you"), "{locale}");
        assert!(html.contains("create an account"), "{locale}");
        assert!(html.contains("details private."), "{locale}");
        assert!(html.contains("Closing paragraph."), "{locale}");
        assert!(
            !html.contains(&format!("href=\"/{locale}/register\"")),
            "{locale}"
        );
        assert!(
            !html.contains(&format!("href=\"/{locale}/login\"")),
            "{locale}"
        );
    }
    drop_pages_schema(root, pool, &schema).await?;
    Ok(())
}

#[test]
fn start_guide_has_client_guidance_and_sign_in_text() -> Result<(), askama::Error> {
    let mut registry = oteryn_ui::Registry::default();
    registry.login = true;
    for lang in ["pl", "en"] {
        let page = StartPage {
            chrome: StartChrome(registry.chrome(
                lang,
                &format!("/{lang}/start"),
                oteryn_ui::Account::Anonymous,
            )),
            title: oteryn_ui::text(lang, "thais-nav-start"),
            body: String::new(),
            ticket_notice: String::new(),
        }
        .render()?;
        let label = oteryn_ui::text(lang, "shell-login");
        let info = oteryn_ui::text(lang, "thais-home-client-info");
        assert!(!label.is_empty() && !info.is_empty());
        assert!(page.contains(&format!(r#"href="/{lang}/login">{label}</a>"#)));
        assert!(page.contains(&format!("<li>{info}</li>")));
    }
    Ok(())
}
