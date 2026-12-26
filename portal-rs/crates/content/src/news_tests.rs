#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;
use axum::{
    body::{Body, to_bytes},
    http::{Request, header},
};
use tower::ServiceExt;
#[test]
fn validation_and_escaping() {
    let mut input = Input {
        reason: "Review news change".into(),
        slug: "valid-news".into(),
        title: "Title".into(),
        body: "Body".into(),
        ..Input::default()
    };
    assert!(input.valid());
    input.slug = "../bad".into();
    assert!(!input.valid());
    assert_eq!(escape("<script>\"&"), "&lt;script&gt;&quot;&amp;");
    assert_eq!(label("pl", "save"), "Zapisz");
    assert_eq!(label("en", "save"), "Save");
}
#[test]
fn tags_have_bounded_canonical_form() {
    assert_eq!(
        parse_tags(" fixes, release-2, fixes ").unwrap(),
        ["fixes", "release-2"]
    );
    assert!(parse_tags(" ").unwrap().is_empty());
    for invalid in ["fixes,,release", "Release", "bad--tag", "a/b", "a_1"] {
        assert_eq!(parse_tags(invalid), Err(StatusCode::UNPROCESSABLE_ENTITY));
    }
    assert!(parse_tags(&"a".repeat(MAX_TAG_LENGTH + 1)).is_err());
    assert!(parse_tags(&["a"; MAX_TAGS + 1].join(",")).is_err());
}

#[tokio::test]
async fn postgres_news_lifecycle() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("Skipping PostgreSQL news test: PORTAL_TEST_DATABASE_URL unset");
        return;
    };
    let root = PgPool::connect(&url).await.unwrap();
    let schema = format!("t11_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await
        .unwrap();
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
        .await
        .unwrap();
    oteryn_db::MIGRATOR
        .run_to(20261122200000, &pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO news(slug,title,body,title_pl,body_pl,published_at)
         VALUES ('undated-legacy-news','Legacy publication','Older content',
                 'Starsza publikacja','Starsza treść','0001-01-01 00:00:00+00 BC')",
    )
    .execute(&pool)
    .await
    .unwrap();
    oteryn_db::migrate(&pool).await.unwrap();
    let slug = format!("news-{}", Uuid::now_v7());
    let mut context = CheckContext {
        account: Uuid::now_v7(),
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: None,
    };
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='content_editor'").bind(context.account).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'editor-test-password','active','en',now())")
        .bind(context.account).bind(format!("{}@example.invalid",context.account)).execute(&pool).await.unwrap();
    context.session_proof = Some(
        crate::test_staff::proof(&pool, context.account)
            .await
            .unwrap(),
    );
    let auth =
        MutationAuthorization::new(std::sync::Arc::new(oteryn_admin::rbac::Authorizer::new(
            pool.clone(),
            oteryn_admin::web::PortalIdentity::configured(pool.clone()),
        )));
    let make = || Input {
        reason: "Review news change".into(),
        slug: slug.clone(),
        title: "<script>Title</script>".into(),
        body: "<img src=x onerror=alert(1)>".into(),
        published_at: "2020-01-01T00:00:00Z".into(),
        ..Input::default()
    };
    let mut missing_reason = make();
    missing_reason.reason.clear();
    assert_eq!(
        save(&pool, &auth, context, None, missing_reason)
            .await
            .unwrap_err(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let mut invalid_tags = make();
    invalid_tags.tags = Some("release,,fixes".into());
    assert_eq!(
        save(&pool, &auth, context, None, invalid_tags)
            .await
            .unwrap_err(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let mut release = make();
    release.slug = "release-2".into();
    release.kind = Some(Kind::Changelog);
    release.tags = Some("updates, release-2".into());
    release.title = "Release 2".into();
    release.body = "Fixes 100% of the reported issues".into();
    save(&pool, &auth, context, None, release).await.unwrap();
    let mut legacy_edit = make();
    legacy_edit.slug = "release-2".into();
    legacy_edit.title = "Release 2 revised".into();
    legacy_edit.body = "Fixes 100% of the reported issues".into();
    let release_id: Uuid = sqlx::query_scalar("SELECT id FROM news WHERE slug=$1")
        .bind(&legacy_edit.slug)
        .fetch_one(&pool)
        .await
        .unwrap();
    save_current(&pool, &auth, context, Some(release_id), legacy_edit)
        .await
        .unwrap();
    let (is_changelog, tags): (bool, Vec<String>) =
        sqlx::query_as("SELECT is_changelog,tags FROM news WHERE id=$1")
            .bind(release_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(is_changelog);
    assert_eq!(tags, ["release-2", "updates"]);
    let mut invalid_date = make();
    invalid_date.published_at = "0001-01-01 00:00:00+00 BC".into();
    assert_eq!(
        save(&pool, &auth, context, None, invalid_date)
            .await
            .unwrap_err(),
        StatusCode::UNPROCESSABLE_ENTITY
    );

    let app = public_router_at(
        pool.clone(),
        PublicOrigin::new(Some("https://portal.example.test/")),
    )
    .layer(Extension(axum::extract::ConnectInfo(news_test_peer())));
    let (status, html) = get_public(&app, "/en/changelog?q=FIXES%20100%25").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains(r#"href="/en/news/release-2""#));
    let (status, html) = get_public(&app, "/en/changelog?q=%25%25").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!html.contains("Release 2"));
    let (status, html) = get_public(&app, "/pl/changelog").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!html.contains("Release 2"));
    let (status, html) = get_public(&app, "/en/news").await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("/en/news/undated-legacy-news"));
    assert!(!html.contains("<time"));
    assert!(!html.contains("Release 2"));
    let (status, rss) = get_public(&app, "/en/news/rss.xml").await;
    assert_eq!(status, StatusCode::OK);
    assert!(rss.contains("<link>https://portal.example.test/en/news</link>"));
    assert!(rss.contains("<link>https://portal.example.test/en/news/undated-legacy-news</link>"));
    assert!(!rss.contains("<pubDate>"));
    assert!(!rss.contains("Release 2"));
    for invalid in [
        "/en/news?year=0",
        "/en/news?month=13",
        "/en/news?year=%2B2020",
        "/en/news?tag=Bad",
        "/en/changelog?page=100001",
        "/en/changelog?q=bad%00query",
    ] {
        assert_eq!(
            get_public(&app, invalid).await.0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    let op_pool = pool.clone();
    let op_auth = auth.clone();
    let mut input = make();
    input.tags = Some("launch".into());
    crate::test_staff::race_account_before_fence(&pool, context.account, async move {
        save(&op_pool, &op_auth, context, None, input).await
    })
    .await
    .unwrap()
    .unwrap();
    let id: Uuid = sqlx::query_scalar("SELECT id FROM news WHERE slug=$1")
        .bind(&slug)
        .fetch_one(&pool)
        .await
        .unwrap();
    let (_, html) = get_public(&app, "/en/news?year=2020&month=1&tag=launch").await;
    assert!(html.contains(&slug) && !html.contains("<script>Title</script>"));
    for filter in ["year=2021", "month=2", "tag=missing"] {
        let (status, html) = get_public(&app, &format!("/en/news?{filter}")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!html.contains(&slug));
    }
    let (_, rss) = get_public(&app, "/en/news/rss.xml").await;
    assert!(rss.contains(&format!(
        "<link>https://portal.example.test/en/news/{slug}</link>"
    )));
    assert!(rss.contains("<category>launch</category>"));
    assert!(rss.contains("<pubDate>Wed, 01 Jan 2020 00:00:00 +0000</pubDate>"));
    assert!(rss.contains("<title>&lt;script&gt;Title&lt;/script&gt;</title>"));
    let (status, rss) = get_public(&app, "/pl/news/rss.xml").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!rss.contains(&slug));
    let revision: String = sqlx::query_scalar("SELECT updated_at::text FROM news WHERE id=$1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    let mut first = make();
    first.expected_revision = revision.clone();
    save(&pool, &auth, context, Some(id), first).await.unwrap();
    let publication: (String, String) = sqlx::query_as(
        "SELECT before->>'published_at',after->>'published_at' FROM audit_log
         WHERE action='cms.news_updated' AND target=$1",
    )
    .bind(id.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(publication.0, publication.1);
    let mut stale = make();
    stale.expected_revision = revision;
    stale.title = "Stale editor overwrite".into();
    assert_eq!(
        save(&pool, &auth, context, Some(id), stale)
            .await
            .unwrap_err(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        article(&pool, "pl", &slug).await.unwrap_err(),
        StatusCode::NOT_FOUND
    );
    let html = article(&pool, "en", &slug).await.unwrap().0;
    assert!(!html.contains("<script>"));
    assert!(html.contains("Title"));
    assert!(!html.contains("<img"));
    let mut input = make();
    input.title_pl = "Tytuł".into();
    input.body_pl = "Treść".into();
    input.translation_published_at = "2020-01-01T00:00:00Z".into();
    let _ = save_current(&pool, &auth, context, Some(id), input)
        .await
        .unwrap();
    assert!(
        article(&pool, "pl", &slug)
            .await
            .unwrap()
            .0
            .contains("Treść")
    );
    assert_eq!(
        save_current(&pool, &auth, context, None, make())
            .await
            .unwrap_err(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let mut changed = make();
    changed.title = "Changed source".into();
    changed.title_pl = "Tytuł".into();
    changed.body_pl = "Treść".into();
    changed.translation_published_at = "2020-01-01T00:00:00Z".into();
    let _ = save_current(&pool, &auth, context, Some(id), changed)
        .await
        .unwrap();
    let mut unchanged = make();
    unchanged.title = "Changed source".into();
    unchanged.title_pl = "Tytuł".into();
    unchanged.body_pl = "Treść".into();
    unchanged.translation_published_at = "2020-01-01T00:00:00Z".into();
    let _ = save_current(&pool, &auth, context, Some(id), unchanged)
        .await
        .unwrap();
    assert_eq!(
        article(&pool, "pl", &slug).await.unwrap_err(),
        StatusCode::NOT_FOUND
    );
    // A new approval stamp must win over source-only invalidation.
    let mut renewed = make();
    renewed.title = "Renewed source".into();
    renewed.title_pl = "Tytuł".into();
    renewed.body_pl = "Treść".into();
    renewed.translation_published_at = "2020-01-02T00:00:00Z".into();
    save_current(&pool, &auth, context, Some(id), renewed)
        .await
        .unwrap();
    assert!(article(&pool, "pl", &slug).await.is_ok());
    let mut reused = make();
    reused.title = "Another source change".into();
    reused.title_pl = "Tytuł".into();
    reused.body_pl = "Treść".into();
    reused.translation_published_at = "2020-01-02T00:00:00Z".into();
    save_current(&pool, &auth, context, Some(id), reused)
        .await
        .unwrap();
    assert_eq!(
        article(&pool, "pl", &slug).await.unwrap_err(),
        StatusCode::NOT_FOUND
    );
    let mut invalid = make();
    invalid.published_at = "invalid".into();
    assert_eq!(
        save_current(&pool, &auth, context, Some(id), invalid)
            .await
            .unwrap_err(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    sqlx::query(
        "UPDATE news SET translation_source_updated_at=updated_at-interval '1 second' WHERE id=$1",
    )
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        article(&pool, "pl", &slug).await.unwrap_err(),
        StatusCode::NOT_FOUND
    );
    sqlx::query("UPDATE news SET published_at=now()+interval '1 day' WHERE id=$1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        article(&pool, "en", &slug).await.unwrap_err(),
        StatusCode::NOT_FOUND
    );
    let (source, original): (i64, String) = sqlx::query_as(
        "SELECT id,snapshot->>'body' FROM editorial_revisions
         WHERE kind='news' AND object_key=$1 ORDER BY id LIMIT 1",
    )
    .bind(id.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    let taken_slug = format!("taken-{id}");
    let mut renamed = make();
    renamed.slug = taken_slug.clone();
    save_current(&pool, &auth, context, Some(id), renamed)
        .await
        .unwrap();
    save_current(&pool, &auth, context, None, make())
        .await
        .unwrap();
    let current: String = sqlx::query_scalar("SELECT updated_at::text FROM news WHERE id=$1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    let attempted = Edit::Restore {
        source,
        form: revisions::Restore {
            reason: "Review news change".into(),
            expected_revision: current,
            reviewed_source_revision: 0,
        },
    };
    assert_eq!(
        save_change(&pool, &auth, context, Some(id), attempted)
            .await
            .unwrap_err(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT slug FROM news WHERE id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap(),
        taken_slug
    );
    sqlx::query("DELETE FROM news WHERE slug=$1")
        .bind(&slug)
        .execute(&pool)
        .await
        .unwrap();
    let expected_revision: String =
        sqlx::query_scalar("SELECT updated_at::text FROM news WHERE id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    let restore = |source| Edit::Restore {
        source,
        form: revisions::Restore {
            reason: "Review news change".into(),
            expected_revision: expected_revision.clone(),
            reviewed_source_revision: 0,
        },
    };
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM editorial_revisions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        save_change(&pool, &auth, context, Some(id), restore(-1))
            .await
            .unwrap_err(),
        StatusCode::BAD_REQUEST
    );

    let role: Uuid =
        sqlx::query_scalar("DELETE FROM account_roles WHERE account_id=$1 RETURNING role_id")
            .bind(context.account)
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='support'",
    )
    .bind(context.account)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        save_change(&pool, &auth, context, Some(id), restore(source))
            .await
            .unwrap_err(),
        StatusCode::FORBIDDEN
    );
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES ($1,$2)")
        .bind(context.account)
        .bind(role)
        .execute(&pool)
        .await
        .unwrap();

    assert_eq!(
        save_change(&pool, &auth, context, Some(id), restore(source))
            .await
            .unwrap()
            .status(),
        StatusCode::FOUND
    );
    let (editor, restored_from, body, draft): (Uuid, i64, String, bool) = sqlx::query_as(
        "SELECT actor,restored_from,snapshot->>'body',snapshot->>'published_at' IS NULL
         FROM editorial_revisions WHERE kind='news' AND object_key=$1 ORDER BY id DESC LIMIT 1",
    )
    .bind(id.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (editor, restored_from, body, draft),
        (context.account, source, original, true)
    );
    assert_eq!(
        save_change(&pool, &auth, context, Some(id), restore(source))
            .await
            .unwrap_err(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM editorial_revisions")
            .fetch_one(&pool)
            .await
            .unwrap(),
        before + 1
    );
    let guarded = oteryn_admin::web::guarded(
        admin_router(pool.clone()),
        pool.clone(),
        oteryn_admin::web::PanelConfig::default(),
        oteryn_admin::web::PendingAuthentication,
        oteryn_admin::web::PendingAuthentication,
        Permission::ManageNews,
    );
    let response = guarded
        .oneshot(
            Request::builder()
                .uri("/admin/news")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let _ = delete(
        State(pool.clone()),
        Extension(context),
        Extension(auth.clone()),
        Path(id),
        Method::POST,
        HeaderMap::new(),
        Form(Revision {
            reason: "Review news change".into(),
            expected_revision: sqlx::query_scalar("SELECT updated_at::text FROM news WHERE id=$1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap(),
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        article(&pool, "en", &slug).await.unwrap_err(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        delete(
            State(pool.clone()),
            Extension(context),
            Extension(auth.clone()),
            Path(id),
            Method::POST,
            HeaderMap::new(),
            Form(Revision {
                reason: "Review news change".into(),
                expected_revision: String::new()
            })
        )
        .await
        .unwrap_err(),
        StatusCode::NOT_FOUND
    );
    let actions: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT action FROM audit_log WHERE target=$1
           AND after->>'reason'='Review news change'
           AND NOT (before ?| ARRAY['title','body','title_pl','body_pl'])
           AND NOT (after ?| ARRAY['title','body','title_pl','body_pl'])
           ORDER BY action",
    )
    .bind(id.to_string())
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        actions,
        [
            "cms.news_created",
            "cms.news_deleted",
            "cms.news_restored",
            "cms.news_updated"
        ]
    );
    let response = app
        .oneshot(
            Request::builder()
                .uri("/en/news?page=0")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(response.headers()[header::CONTENT_LANGUAGE], "en");
    let body = to_bytes(response.into_body(), 100_000).await.unwrap();
    let html = std::str::from_utf8(&body).unwrap();
    assert!(html.contains(r#"role="alert">Choose a valid result page.</p>"#));

    sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(context.account)
        .execute(&pool)
        .await
        .unwrap();
    let mut denied_release = make();
    denied_release.kind = Some(Kind::Changelog);
    assert_eq!(
        save(&pool, &auth, context, None, denied_release)
            .await
            .unwrap_err(),
        StatusCode::FORBIDDEN
    );
    let role: Uuid = sqlx::query_scalar("INSERT INTO roles(key) VALUES ('news_test') RETURNING id")
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES ($1,$2)")
        .bind(context.account)
        .bind(role)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES ($1,'admin.access')")
        .bind(role)
        .execute(&pool)
        .await
        .unwrap();
    let guarded = || {
        with_editor_csrf_limit(oteryn_admin::web::guarded(
            admin_router(pool.clone()),
            pool.clone(),
            oteryn_admin::web::PanelConfig {
                admin_panel: true,
                host: "staff.test".into(),
            },
            Identity(context.account),
            oteryn_admin::web::PortalIdentity::configured(pool.clone()),
            Permission::ManageNews,
        ))
    };
    let request = || {
        Request::builder()
            .uri("/admin/news/create?lang=en")
            .header("host", "staff.test")
            .body(Body::empty())
            .unwrap()
    };
    assert_eq!(
        guarded().oneshot(request()).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES ($1,'cms.news.manage')")
        .bind(role)
        .execute(&pool)
        .await
        .unwrap();
    let response = guarded().oneshot(request()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let body = String::from_utf8(
        to_bytes(response.into_body(), 100000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(body.contains("name=\"_csrf\""));
    let token = body
        .split("name=\"_csrf\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    crate::test_staff::browser(&pool, context.account, &cookie)
        .await
        .unwrap();
    legacy_baseline_restore(&pool, context.account, &cookie, token).await;
    let request_key = body
        .split("name=\"request_key\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let mutation = |token: &str, key: &str, title: &str| {
        let key_field = if key.is_empty() {
            String::new()
        } else {
            format!("&request_key={key}")
        };
        Request::builder()
            .method("POST")
            .uri("/admin/news")
            .header("host", "staff.test")
            .header("origin", "https://staff.test")
            .header("cookie", &cookie)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "_csrf={token}&reason=Review+news+change{key_field}&slug=browser-news&title={title}&body=Body&published_at="
            )))
            .unwrap()
    };
    assert_eq!(
        guarded()
            .oneshot(mutation("bad", request_key, "Browser"))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    for language in [oteryn_web::Language::Pl, oteryn_web::Language::En] {
        let mut request = mutation(token, request_key, "");
        *request.uri_mut() = format!("/admin/news?lang={}", language.code())
            .parse()
            .unwrap();
        *request.body_mut() = Body::from(format!(
            "_csrf={token}&reason=Review+news+change&request_key={request_key}&slug=browser-news&title=&body=Body&published_at="
        ));
        let refused = guarded().oneshot(request).await.unwrap();
        assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            to_bytes(refused.into_body(), 1024).await.unwrap().as_ref(),
            language.text("error-422-description").as_bytes()
        );
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM news WHERE slug='browser-news'")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
    let created = guarded()
        .oneshot(mutation(token, request_key, "Browser"))
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::FOUND);
    let replay = guarded()
        .oneshot(mutation(token, request_key, "Browser"))
        .await
        .unwrap();
    assert_eq!(replay.status(), StatusCode::FOUND);
    assert_eq!(created.headers()["location"], replay.headers()["location"]);
    let legacy = guarded()
        .oneshot(mutation(token, "", "Browser"))
        .await
        .unwrap();
    assert_eq!(legacy.status(), StatusCode::FOUND);
    assert_eq!(created.headers()["location"], legacy.headers()["location"]);
    assert_eq!(
        guarded()
            .oneshot(mutation(token, "", "Changed"))
            .await
            .unwrap()
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    for (key, title, status) in [
        (request_key, "Modified", StatusCode::CONFLICT),
        (
            &Uuid::now_v7().to_string(),
            "Browser",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        assert_eq!(
            guarded()
                .oneshot(mutation(token, key, title))
                .await
                .unwrap()
                .status(),
            status
        );
    }
    let browser_id: Uuid = sqlx::query_scalar("SELECT id FROM news WHERE slug='browser-news'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let audit_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action='cms.news_created' AND target=$1",
    )
    .bind(browser_id.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(audit_count, 1);
    let edit_path = format!("/admin/news/{browser_id}/edit");
    let update_path = format!("/admin/news/{browser_id}");
    let stale = browser_news_revision(guarded(), &cookie, &edit_path).await;
    assert_eq!(
        browser_news_submit(
            guarded(),
            &cookie,
            token,
            &update_path,
            &stale,
            "First editor",
            "POST",
        )
        .await,
        StatusCode::FOUND
    );
    let revision = browser_news_revision(guarded(), &cookie, &edit_path).await;
    assert_eq!(
        browser_news_submit(
            guarded(),
            &cookie,
            token,
            &update_path,
            &revision,
            "First editor",
            "PUT",
        )
        .await,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        browser_news_submit(
            guarded(),
            &cookie,
            token,
            &update_path,
            &stale,
            "Stale overwrite",
            "POST",
        )
        .await,
        StatusCode::CONFLICT
    );
    let refused = guarded()
        .oneshot(
            Request::delete(&update_path)
                .header("host", "staff.test")
                .header("origin", "https://staff.test")
                .header("cookie", &cookie)
                .header("accept-language", "en")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "_csrf={token}&reason=Review+news+change&expected_revision=old"
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    assert_eq!(
        to_bytes(refused.into_body(), 1024).await.unwrap().as_ref(),
        b"The news entry changed after you opened the form. Reload and try again."
    );
    assert_eq!(
        browser_news_submit(
            guarded(),
            &cookie,
            token,
            &format!("{update_path}/delete"),
            &stale,
            "Stale delete",
            "POST",
        )
        .await,
        StatusCode::CONFLICT
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT title FROM news WHERE id=$1")
            .bind(browser_id)
            .fetch_one(&pool)
            .await
            .unwrap(),
        "First editor"
    );

    let image_a = Uuid::now_v7();
    let image_b = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO media(id,alt_text,mime_type,width,height,content,sha256)
         SELECT id,'Cover image','image/png',1,1,'test'::bytea,sha256('test'::bytea)
         FROM unnest($1::uuid[]) AS id",
    )
    .bind([image_a, image_b].as_slice())
    .execute(&pool)
    .await
    .unwrap();
    let media_permission = async |grant| {
        let sql = if grant {
            "INSERT INTO role_permissions(role_id,permission) VALUES ($1,'media.manage')"
        } else {
            "DELETE FROM role_permissions WHERE role_id=$1 AND permission='media.manage'"
        };
        sqlx::query(sql).bind(role).execute(&pool).await.unwrap();
    };
    media_permission(true).await;
    let empty_source: i64 = sqlx::query_scalar(
        "SELECT id FROM editorial_revisions WHERE kind='news' AND object_key=$1 ORDER BY id LIMIT 1",
    )
    .bind(browser_id.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    for (image, title) in [(image_a, "Earlier cover"), (image_b, "Newer cover")] {
        let input = Input {
            reason: "Review news change".into(),
            slug: "browser-news".into(),
            title: title.into(),
            body: title.into(),
            media_id: Some(image.to_string()),
            ..Input::default()
        };
        save_current(&pool, &auth, context, Some(browser_id), input)
            .await
            .unwrap();
    }
    let image_source: i64 = sqlx::query_scalar(
        "SELECT id FROM editorial_revisions
         WHERE kind='news' AND object_key=$1 AND snapshot->>'media_id'=$2",
    )
    .bind(browser_id.to_string())
    .bind(image_a.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    let restore = async |source| {
        let version = browser_news_revision(guarded(), &cookie, &edit_path).await;
        let version = version.replace('+', "%2B").replace(' ', "%20");
        guarded()
            .oneshot(
                Request::post(format!("{update_path}/revisions/{source}/restore"))
                    .header("host", "staff.test")
                    .header("origin", "https://staff.test")
                    .header("cookie", &cookie)
                    .header("accept-language", "en")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!(
                        "_csrf={token}&reason=Review+news+change&expected_revision={version}"
                    )))
                    .unwrap(),
            )
            .await
            .unwrap()
    };
    let article_state = async || {
        sqlx::query_as::<_, (String, Option<Uuid>, bool, i64, i64)>(
            "SELECT title,media_id,published_at IS NULL,
                (SELECT count(*) FROM editorial_revisions WHERE kind='news' AND object_key=$1::uuid::text),
                (SELECT count(*) FROM audit_log WHERE action='cms.news_restored' AND target=$1::uuid::text)
             FROM news WHERE id=$1",
        )
        .bind(browser_id)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    let (_, _, _, revisions_before, audits_before) = article_state().await;
    assert_eq!(restore(image_source).await.status(), StatusCode::FOUND);
    let restored = article_state().await;
    assert_eq!(
        restored,
        (
            "Earlier cover".into(),
            Some(image_a),
            true,
            revisions_before + 1,
            audits_before + 1
        )
    );
    let revision: i64 = sqlx::query_scalar(
        "SELECT (extract(epoch FROM updated_at)*1000000)::bigint FROM news WHERE id=$1",
    )
    .bind(browser_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let preview_request = async |version: i64| {
        guarded()
            .oneshot(
                Request::get(format!("/admin/news/{browser_id}/preview/en/{version}"))
                    .header("host", "staff.test")
                    .header("cookie", &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
    };
    let preview = preview_request(revision).await;
    assert_eq!(preview.status(), StatusCode::OK);
    assert_eq!(preview.headers()["x-robots-tag"], "noindex, nofollow");
    let html = String::from_utf8(
        to_bytes(preview.into_body(), 100000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains(&format!(r#"src="/admin/media/{image_a}/content""#)));
    assert!(html.contains(r#"alt="Cover image""#));
    assert!(html.contains(&label("en", "news")));
    assert!(!html.contains("/discussion"));
    assert_eq!(
        preview_request(revision - 1).await.status(),
        StatusCode::NOT_FOUND
    );
    sqlx::query("UPDATE media SET content='other'::bytea WHERE id=$1")
        .bind(image_a)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        preview_request(revision).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    sqlx::query("UPDATE media SET content='test'::bytea WHERE id=$1")
        .bind(image_a)
        .execute(&pool)
        .await
        .unwrap();
    media_permission(false).await;
    assert_eq!(
        preview_request(revision).await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(restore(empty_source).await.status(), StatusCode::FORBIDDEN);
    assert_eq!(article_state().await, restored);
    media_permission(true).await;
    assert_eq!(restore(empty_source).await.status(), StatusCode::FOUND);
    let cleared = article_state().await;
    assert_eq!(cleared.1, None);
    sqlx::query("DELETE FROM media WHERE id=$1")
        .bind(image_a)
        .execute(&pool)
        .await
        .unwrap();
    let refused = restore(image_source).await;
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    let html = to_bytes(refused.into_body(), 100_000).await.unwrap();
    assert!(
        String::from_utf8_lossy(&html).contains("This revision’s image is no longer available.")
    );
    assert_eq!(article_state().await, cleared);

    let current = browser_news_revision(guarded(), &cookie, &edit_path).await;
    let history = guarded()
        .oneshot(
            Request::get(format!("{update_path}/revisions"))
                .header(header::HOST, "staff.test")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(history.status(), StatusCode::OK);
    let history = to_bytes(history.into_body(), 100_000).await.unwrap();
    let titles: Vec<_> = std::str::from_utf8(&history)
        .unwrap()
        .split("<h3>#")
        .skip(1)
        .map(|row| {
            row.split_once(" · ")
                .unwrap()
                .1
                .split("</h3>")
                .next()
                .unwrap()
        })
        .collect();
    // The list is newest saved first, independent of revision ID order.
    let expected: Vec<String> = sqlx::query_scalar(
        "SELECT snapshot->>'title' FROM editorial_revisions
         WHERE kind='news' AND object_key=$1 AND locale=''
         ORDER BY saved_at DESC, id DESC LIMIT 10",
    )
    .bind(browser_id.to_string())
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(titles, expected);
    assert_eq!(
        browser_news_submit(
            guarded(),
            &cookie,
            token,
            &format!("{update_path}/delete"),
            &current,
            "Reviewed delete",
            "POST",
        )
        .await,
        StatusCode::FOUND
    );
    assert_eq!(
        guarded()
            .oneshot(mutation(token, &Uuid::now_v7().to_string(), "Browser"))
            .await
            .unwrap()
            .status(),
        StatusCode::FOUND
    );
    let end = guarded()
        .oneshot(
            Request::get(format!("{update_path}/revisions?before=1"))
                .header(header::HOST, "staff.test")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(end.status(), StatusCode::OK);
    let end = to_bytes(end.into_body(), 100_000).await.unwrap();
    let end = std::str::from_utf8(&end).unwrap();
    assert!(end.contains(r#"href="/admin/news""#));
    assert!(!end.contains("<h3>#"));
    assert!(!end.contains(r#"method="post""#));

    let recreated: Uuid = sqlx::query_scalar("SELECT id FROM news WHERE slug='browser-news'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let revision =
        browser_news_revision(guarded(), &cookie, &format!("/admin/news/{recreated}/edit")).await;
    assert_eq!(
        browser_news_submit(
            guarded(),
            &cookie,
            token,
            &format!("/admin/news/{recreated}"),
            &revision,
            "Reviewed delete",
            "DELETE",
        )
        .await,
        StatusCode::SEE_OTHER
    );
    let submit = async |path: &str, form: String| {
        guarded()
            .oneshot(
                Request::post(path)
                    .header("host", "staff.test")
                    .header("origin", "https://staff.test")
                    .header("cookie", &cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(form))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
    };
    // Four-byte characters use 12 bytes each in a native URL-encoded form.
    let encoded_body = "%F0%9F%8C%8D".repeat(100_000);
    let large_fields = format!(
        "slug=long-bilingual-news&title=News&title_pl=Aktualnosci&body={encoded_body}&body_pl={encoded_body}&published_at="
    );
    assert_eq!(
        submit(
            "/admin/news",
            format!("_csrf={token}&reason=Review+news+change&{large_fields}&action=save")
        )
        .await,
        StatusCode::FOUND,
    );
    let long_id: Uuid = sqlx::query_scalar("SELECT id FROM news WHERE slug='long-bilingual-news'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let long_path = format!("/admin/news/{long_id}");
    let revision: String = sqlx::query_scalar("SELECT updated_at::text FROM news WHERE id=$1")
        .bind(long_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    let revision = revision.replace('+', "%2B").replace(' ', "%20");
    let schedule = format!(
        "{large_fields}&reason=Review+news+change&expected_revision={revision}&action=schedule&schedule_at=2099-01-01T00:00:00Z"
    );
    assert_eq!(
        submit(
            &long_path,
            format!("{schedule}&_csrf={token}&_csrf={token}")
        )
        .await,
        StatusCode::FORBIDDEN,
    );
    assert_eq!(
        submit(
            &long_path,
            format!("{schedule}&_csrf={token}&padding={}", "x".repeat(16_384))
        )
        .await,
        StatusCode::PAYLOAD_TOO_LARGE,
    );
    assert_eq!(
        submit(&long_path, format!("{schedule}&_csrf={token}")).await,
        StatusCode::FOUND,
    );
    assert_eq!(
        sqlx::query_as::<_, (i32, i32, bool)>(
            "SELECT length(body), length(body_pl), published_at=translation_published_at
             AND published_at>now() FROM news WHERE id=$1",
        )
        .bind(long_id)
        .fetch_one(&pool)
        .await
        .unwrap(),
        (100_000, 100_000, true),
    );
    assert_eq!(
        submit(
            &format!("{long_path}/delete"),
            format!("{large_fields}&_csrf={token}")
        )
        .await,
        StatusCode::PAYLOAD_TOO_LARGE,
    );
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema)
        .await
        .unwrap();
    eprintln!("postgres_news_lifecycle duration: {:?}", started.elapsed());
}

async fn legacy_baseline_restore(pool: &PgPool, actor: Uuid, cookie: &str, csrf: &str) {
    let slug = "undated-legacy-news";
    let (id, baseline): (Uuid, i64) = sqlx::query_as(
        "SELECT n.id,r.id FROM news n JOIN editorial_revisions r ON r.object_key=n.id::text
         WHERE n.slug=$1 AND r.kind='news' AND r.baseline
           AND NOT (r.snapshot ?| ARRAY['is_changelog','tags'])",
    )
    .bind(slug)
    .fetch_one(pool)
    .await
    .unwrap();
    let edit = format!("/admin/news/{id}");
    let history = format!("{edit}/revisions");
    let restore = format!("{history}/{baseline}/restore");
    let reply: Uuid = sqlx::query_scalar(
        "INSERT INTO news_discussion_replies(news_id,author_id,body)
         VALUES ($1,$2,'Earlier reply') RETURNING id",
    )
    .bind(id)
    .bind(actor)
    .fetch_one(pool)
    .await
    .unwrap();
    let browser = |enabled, lang: &str| {
        oteryn_admin::web::guarded(
            admin_router(pool.clone()),
            pool.clone(),
            oteryn_admin::web::PanelConfig {
                admin_panel: enabled,
                host: "staff.test".into(),
            },
            Identity(actor),
            oteryn_admin::web::PortalIdentity::configured(pool.clone()),
            Permission::ManageNews,
        )
        .layer(Extension(oteryn_ui::Chrome {
            lang: lang.into(),
            ..Default::default()
        }))
    };
    let get = async |app: &Router, path: &str| {
        let response = app
            .clone()
            .oneshot(
                Request::get(path)
                    .header("host", "staff.test")
                    .header("cookie", cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let html = to_bytes(response.into_body(), 200_000).await.unwrap();
        (status, String::from_utf8(html.to_vec()).unwrap())
    };
    let post = async |app: &Router, path: &str, token: &str, fields: &str| {
        app.clone()
            .oneshot(
                Request::post(path)
                    .header("host", "staff.test")
                    .header("origin", "https://staff.test")
                    .header("cookie", cookie)
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(format!("_csrf={token}&{fields}")))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
    };
    let hidden = |html: &str, name| {
        html.split_once(&format!("name=\"{name}\" value=\""))
            .unwrap()
            .1
            .split_once('"')
            .unwrap()
            .0
            .replace('+', "%2B")
            .replace(' ', "%20")
    };
    let counts = async || {
        sqlx::query_as::<_, (i64, i64)>(
            "SELECT (SELECT count(*) FROM editorial_revisions WHERE kind='news' AND object_key=$1),
                    (SELECT count(*) FROM audit_log WHERE action='cms.news_restored' AND target=$1)",
        )
        .bind(id.to_string())
        .fetch_one(pool)
        .await
        .unwrap()
    };
    let edit_form = format!("{edit}/edit");
    for (lang, title, restore_label) in [
        ("en", "Legacy publication", "Restore as draft"),
        ("pl", "Starsza publikacja", "Przywróć jako szkic"),
    ] {
        let staff = browser(true, lang);
        let (_, form) = get(&staff, &edit_form).await;
        assert!(form.contains(&format!("href=\"{history}\"")));
        assert_eq!(
            post(
                &staff,
                &edit,
                csrf,
                &format!(
                    "reason=Review+news+change&request_key={}&expected_revision={}&slug={slug}&title=Later+release&body=New+content&kind=changelog&tags=release-only&published_at=",
                    Uuid::now_v7(),
                    hidden(&form, "expected_revision")
                )
            )
            .await,
            StatusCode::FOUND
        );
        let (before_revisions, before_audits) = counts().await;
        let modern_revision = sqlx::query_scalar::<_, i64>(
            "SELECT max(id) FROM editorial_revisions WHERE kind='news' AND object_key=$1",
        )
        .bind(id.to_string())
        .fetch_one(pool)
        .await
        .unwrap();
        let (status, page) = get(&staff, &history).await;
        assert_eq!(status, StatusCode::OK);
        assert!(page.contains(&format!("<html lang=\"{lang}\">")));
        assert!(page.contains(restore_label));
        let form_for = |path| {
            let form = page.split_once(&format!("action=\"{path}\"")).unwrap().1;
            format!(
                "reason=Review+news+change&expected_revision={}&reviewed_source_revision={}",
                hidden(form, "expected_revision"),
                hidden(form, "reviewed_source_revision")
            )
        };
        let baseline_form = form_for(&restore);
        let off = browser(false, lang);
        for path in ["/admin/news", &edit_form, &history] {
            let (status, html) = get(&off, path).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert!(!html.contains(&restore));
        }
        assert_eq!(
            post(&off, &restore, csrf, &baseline_form).await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            post(&staff, &restore, "bad", &baseline_form).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            post(&staff, &restore, csrf, "expected_revision=").await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(counts().await, (before_revisions, before_audits));

        assert_eq!(
            post(&staff, &restore, csrf, &baseline_form).await,
            StatusCode::FOUND
        );
        let live: (bool, Vec<String>, bool, String, String) = sqlx::query_as(
            "SELECT is_changelog,tags,published_at IS NULL AND translation_published_at IS NULL,
                    title,title_pl FROM news WHERE id=$1",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(
            live,
            (
                false,
                vec![],
                true,
                "Legacy publication".into(),
                "Starsza publikacja".into()
            )
        );

        // Rebuild the router and replay the original submission against durable state.
        let restarted = browser(true, lang);
        assert_eq!(
            post(&restarted, &restore, csrf, &baseline_form).await,
            StatusCode::CONFLICT
        );
        assert_eq!(counts().await, (before_revisions + 1, before_audits + 1));
        let (revision, snapshot): (i64, serde_json::Value) = sqlx::query_as(
            "SELECT id,snapshot FROM editorial_revisions
             WHERE kind='news' AND object_key=$1 AND restored_from=$2 ORDER BY id DESC LIMIT 1",
        )
        .bind(id.to_string())
        .bind(baseline)
        .fetch_one(pool)
        .await
        .unwrap();
        let (before, after): (serde_json::Value, serde_json::Value) = sqlx::query_as(
            "SELECT before,after FROM audit_log WHERE actor=$1 AND target=$2
             AND action='cms.news_restored' ORDER BY id DESC LIMIT 1",
        )
        .bind(actor)
        .bind(id.to_string())
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(before["is_changelog"], json!(true));
        assert_eq!(after["restored_from"], json!(baseline));
        for values in [&snapshot, &after] {
            assert_eq!(values["is_changelog"], json!(false));
        }
        assert_eq!(snapshot["tags"], json!([]));
        let (_, queue) = get(&restarted, "/admin/news").await;
        assert!(queue.contains(&format!(">{title}</a> · {}", label(lang, "news"))));
        let (status, form) = get(&restarted, &edit_form).await;
        assert_eq!(status, StatusCode::OK);
        assert!(form.contains("<option value=\"news\" selected>"));
        assert!(form.contains("name=\"tags\" value=\"\""));
        let (status, comparison) = get(
            &restarted,
            &format!("{history}?from={modern_revision}&to={revision}"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(comparison.contains(&format!("\n{}</textarea>", label(lang, "news"))));
        assert!(comparison.contains("release-only"));
    }

    let staff = browser(true, "en");
    let public = public_router_at(
        pool.clone(),
        PublicOrigin::new(Some("https://portal.example.test")),
    )
    .merge(browser(false, "en"))
    .layer(Extension(axum::extract::ConnectInfo(news_test_peer())));
    for lang in ["en", "pl"] {
        let path = format!("/{lang}/news/{slug}");
        assert_eq!(get_public(&public, &path).await.0, StatusCode::NOT_FOUND);
        assert!(
            !get_public(&public, &format!("/{lang}/news"))
                .await
                .1
                .contains(&path)
        );
        let (status, review) = get(
            &staff,
            &format!("/admin/news/discussions/{reply}?lang={lang}"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(!review.contains(&format!("/en/news/{slug}/discussion")));
    }
    let (_, form) = get(&staff, &edit_form).await;
    assert_eq!(
        post(
            &staff,
            &edit,
            csrf,
            &format!(
                "reason=Review+news+change&request_key={}&expected_revision={}&slug={slug}&title=Legacy+publication&body=Older+content&title_pl=Starsza+publikacja&body_pl=Starsza+tre%C5%9B%C4%87&published_at=2020-01-01T00:00:00Z&translation_published_at=2020-01-01T00:00:00Z",
                Uuid::now_v7(),
                hidden(&form, "expected_revision")
            )
        )
        .await,
        StatusCode::FOUND
    );
    for lang in [oteryn_web::Language::En, oteryn_web::Language::Pl] {
        let path = format!("/{}/news/{slug}", lang.code());
        let (status, review) = get(
            &staff,
            &format!("/admin/news/discussions/{reply}?lang={}", lang.code()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(review.contains(&format!("/en/news/{slug}/discussion")));
        for (archive, includes) in [
            (format!("/{}/news", lang.code()), true),
            (format!("/news?lang={}", lang.code()), true),
            (format!("/{}/news?tag=release-only", lang.code()), false),
            (format!("/{}/changelog", lang.code()), false),
            (format!("/{}/news/rss.xml", lang.code()), true),
        ] {
            let (status, html) = get_public(&public, &archive).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(html.contains(&path), includes, "{archive}");
            assert!(!html.contains("<category>release-only</category>"));
        }
        let discussion = format!("{path}/discussion");
        let (status, article) = get_public(&public, &path).await;
        assert_eq!(status, StatusCode::OK);
        assert!(article.contains(&discussion));
        assert_eq!(get_public(&public, &discussion).await.0, StatusCode::OK);
        assert!(
            headlines(pool, lang, 10)
                .await
                .unwrap()
                .iter()
                .any(|item| item.url == path)
        );
    }
    assert_eq!(
        get_public(&public, &format!("/news/{slug}")).await.0,
        StatusCode::OK
    );
}

#[derive(Clone)]
struct Identity(Uuid);
impl oteryn_admin::web::StaffSession for Identity {
    async fn resolve(&self, _: &BrowserSession) -> Option<oteryn_admin::web::StaffIdentity> {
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

#[test]
fn news_document_keeps_body_in_the_selected_theme() {
    for lang in ["pl", "en"] {
        let html = page(lang, "<Untrusted title>", "<p>Article</p>".into()).0;
        assert!(html.contains(&format!("lang=\"{lang}\"")));
        assert!(html.contains("</head><body class=\"op-theme\">"));
        assert!(!html.contains("<Untrusted title>"));
        assert!(html.contains("Untrusted title"));
        assert!(html.ends_with("</main></body></html>"));
    }
}
#[test]
fn home_excerpt_and_date() {
    assert_eq!(super::excerpt("a  b\nc", 10), "a b c");
    let long = "słowo ".repeat(40);
    let cut = super::excerpt(&long, 30);
    assert!(cut.ends_with('…') && cut.chars().count() <= 31);
    assert_eq!(super::display_date("pl", "2026-11-07"), "07.11.2026");
    assert_eq!(super::display_date("en", "2026-11-07"), "2026-11-07");
}

#[tokio::test]
async fn postgres_pagination_language_and_caps() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")
        .expect("PORTAL_TEST_DATABASE_URL required for pagination regression");
    let root = PgPool::connect(&url).await.unwrap();
    let schema = format!("t11_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&root)
        .await
        .unwrap();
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
        .await
        .unwrap();
    oteryn_db::MIGRATOR
        .run_to(20261122200000, &pool)
        .await
        .unwrap();
    // The archive migration restricts new dates and keeps existing rows readable.
    sqlx::query(
        "INSERT INTO news(slug,title,body,published_at)
         VALUES('long-horizon','Long horizon','English body','12000-01-01T00:00:00Z')",
    )
    .execute(&pool)
    .await
    .unwrap();
    oteryn_db::migrate(&pool).await.unwrap();

    sqlx::query("INSERT INTO news(slug,title,body,published_at) SELECT 'pagination-'||n,'English news','English body',now() FROM generate_series(1,26) n").execute(&pool).await.unwrap();
    let app =
        public_router(pool.clone()).layer(Extension(axum::extract::ConnectInfo(news_test_peer())));
    for (path, lang) in [("/news", "en"), ("/news?lang=pl", "pl")] {
        let response = app
            .clone()
            .oneshot(
                Request::get(path)
                    .header("accept-language", "en")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-language"], lang);
        let body = to_bytes(response.into_body(), 100000).await.unwrap();
        assert!(
            std::str::from_utf8(&body)
                .unwrap()
                .contains(&format!("lang=\"{lang}\""))
        );
    }
    let response = app
        .clone()
        .oneshot(Request::get("/news?lang=en").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(
        to_bytes(response.into_body(), 100000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(
        html.replace("&#38;", "&amp;")
            .contains(r#"href="?page=2&amp;lang=en" rel="next""#)
    );
    assert!(html.contains("/en/news/pagination-26"));
    assert!(!html.contains("/en/news/pagination-16"));
    let response = app
        .clone()
        .oneshot(
            Request::get("/news?page=2&lang=en")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(
        to_bytes(response.into_body(), 100000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains("English news"));
    assert!(html.contains("/en/news/pagination-16"));
    assert!(!html.contains("/en/news/pagination-26"));
    let budget = ratelimit::NamedPolicy::PublicGameData;
    sqlx::query(
        "WITH filled AS (
             UPDATE web_rate_limits SET count=$1 WHERE limiter_name=$2
             RETURNING limiter_name,key_hash,window_start
         )
         INSERT INTO web_rate_limits(limiter_name,key_hash,window_start,count)
         SELECT limiter_name,key_hash,window_start+make_interval(secs=>$3),$1
           FROM filled
         ON CONFLICT DO NOTHING",
    )
    .bind(budget.limit())
    .bind(budget.name())
    .bind(budget.window_seconds() as f64)
    .execute(&pool)
    .await
    .unwrap();
    let response = app
        .oneshot(
            Request::get("/en/changelog?q=release")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(
        response.headers()["retry-after"]
            .to_str()
            .unwrap()
            .parse::<u64>()
            .unwrap()
            > 0
    );
    sqlx::query(
        "INSERT INTO news(slug,title,body,published_at)
         VALUES('new-long-horizon','New archive horizon','English body','9999-01-01T00:00:00Z')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let response = admin_listing(
        &pool,
        Options {
            lang: Some("en".into()),
            ..Options::default()
        },
        "en",
        false,
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let html = to_bytes(response.into_body(), 100000).await.unwrap();
    let html = String::from_utf8_lossy(&html);
    assert!(html.contains("Long horizon"));
    assert!(html.contains("New archive horizon"));
    assert!(html.contains("Scheduled"));

    for number in [100000, 4] {
        let q = Options {
            lang: Some("en".into()),
            page: Some(number),
            ..Options::default()
        };
        let peer = ([127, 0, 0, 2], 12345).into();
        let archive = public_router(pool.clone()).layer(Extension(axum::extract::ConnectInfo::<
            std::net::SocketAddr,
        >(peer)));
        for path in [
            format!("/en/news?page={number}"),
            format!("/news?page={number}&lang=en"),
        ] {
            let (status, page) = get_public(&archive, &path).await;
            assert_eq!(status, StatusCode::OK);
            assert!(!page.contains(r#"rel="next""#));
            assert!(!page.contains(&format!("?page={}", number + 1)));
            let previous = format!(r#"href="?page={}&amp;lang=en" rel="prev""#, number - 1);
            assert!(page.replace("&#38;", "&amp;").contains(&previous));
            assert_eq!(page.matches("?page=").count(), 1);
        }
        let response = admin_listing(&pool, q, "en", false).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let html = to_bytes(response.into_body(), 100000).await.unwrap();
        assert!(!String::from_utf8_lossy(&html).contains("?page="));
    }
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&root, &schema)
        .await
        .unwrap();
    eprintln!(
        "postgres_pagination_language_and_caps duration: {:?}",
        started.elapsed()
    );
}

fn news_test_peer() -> std::net::SocketAddr {
    ([127, 0, 0, 1], 12345).into()
}

async fn get_public(app: &Router, path: &str) -> (StatusCode, String) {
    let response = app
        .clone()
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    (
        response.status(),
        String::from_utf8(
            to_bytes(response.into_body(), 100_000)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap(),
    )
}

async fn save_current(
    pool: &PgPool,
    auth: &MutationAuthorization,
    context: CheckContext,
    id: Option<Uuid>,
    mut input: Input,
) -> Result<Response, StatusCode> {
    if let Some(id) = id {
        input.expected_revision =
            sqlx::query_scalar("SELECT updated_at::text FROM news WHERE id=$1")
                .bind(id)
                .fetch_one(pool)
                .await
                .map_err(unavailable)?;
    }
    save(pool, auth, context, id, input).await
}

async fn browser_news_revision(app: Router, cookie: &str, path: &str) -> String {
    let response = app
        .oneshot(
            Request::get(path)
                .header("host", "staff.test")
                .header("cookie", cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(
        to_bytes(response.into_body(), 200000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    html.split("name=\"expected_revision\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .to_owned()
}
async fn browser_news_submit(
    app: Router,
    cookie: &str,
    csrf: &str,
    path: &str,
    version: &str,
    title: &str,
    method: &str,
) -> StatusCode {
    let version = version.replace('+', "%2B").replace(' ', "%20");
    app.oneshot(Request::builder().method(method).uri(path).header("host","staff.test").header("origin","https://staff.test").header("cookie",cookie).header("content-type","application/x-www-form-urlencoded")
        .body(Body::from(format!("_csrf={csrf}&reason=Review+news+change&expected_revision={version}&slug=browser-news&title={title}&body=Reviewed+body&published_at="))).unwrap()).await.unwrap().status()
}

#[tokio::test]
async fn article_discussion_post_requires_browser_csrf() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgresql://localhost/unused")
        .unwrap();
    let response = configured_router(pool)
        .unwrap()
        .oneshot(
            Request::post("/en/news/published/discussion")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from("body=Reply"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[test]
fn cover_sources_match_the_edition_and_dimensions() {
    let id = Uuid::now_v7();
    for (width, height, small) in [(800, 400, 320), (400, 800, 160)] {
        for staff in [true, false] {
            let cover = ArticleImage::new(id, "Map".into(), width, height, true, staff);
            let (thumbnail, descriptor) = cover.thumbnail.unwrap();
            assert_eq!(descriptor, small);
            if staff {
                assert_eq!(thumbnail, format!("/admin/media/{id}/thumbnail"));
                assert_eq!(cover.src, format!("/admin/media/{id}/content"));
            } else {
                assert_eq!(thumbnail, format!("/news/media/{id}"));
                assert_eq!(cover.src, format!("/news/media/{id}?size=full"));
            }
        }
    }
    assert!(
        ArticleImage::new(id, String::new(), 120, 80, false, false)
            .thumbnail
            .is_none()
    );
}
