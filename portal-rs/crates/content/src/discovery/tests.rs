use super::staff::{Error, Kind, Settings, save};
use oteryn_admin::{
    rbac::{Authorizer, Error as AuthorityError},
    web::PortalIdentity,
};
use uuid::Uuid;

#[test]
fn menu_keys_and_position_are_validated() {
    let mut settings = Settings {
        placement: "world".into(),
        menu_key: "editor-calendar".into(),
        menu_label_en: "Calendar".into(),
        menu_label_pl: "Kalendarz".into(),
        ..Settings::default()
    };
    assert!(settings.valid());
    for key in ["javascript:open(1)", "//example.invalid", "bad/menu", ""] {
        settings.menu_key = key.into();
        assert!(!settings.valid());
    }
    settings.menu_key = "calendar".into();
    settings.menu_position = 9;
    assert!(!settings.valid());
}

#[tokio::test]
async fn editorial_discovery_lifecycle() -> crate::last_wait_tests::TestResult {
    if std::env::var_os("PORTAL_TEST_DATABASE_URL").is_none() {
        return Ok(());
    }
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = crate::last_wait_tests::TestDb::open().await?;
    let auth = Authorizer::new(db.pool.clone(), PortalIdentity::configured(db.pool.clone()));
    let published: Uuid = sqlx::query_scalar(
        "INSERT INTO news(slug,title,body,published_at,title_pl,body_pl,translation_published_at,translation_source_updated_at)
         VALUES ('calendar','Calendar','English',now(),'Kalendarz','Polski',now(),now()) RETURNING id",
    )
    .fetch_one(&db.pool)
    .await?;
    let second: Uuid = sqlx::query_scalar(
        "INSERT INTO news(slug,title,body,published_at,title_pl,body_pl,translation_published_at,translation_source_updated_at)
         VALUES ('second','Updates','English',now(),'Aktualności','Polski',now(),now()) RETURNING id",
    )
    .fetch_one(&db.pool)
    .await?;
    let draft: Uuid = sqlx::query_scalar(
        "INSERT INTO news(slug,title,body,published_at)
         VALUES ('draft','Draft','English',now()+interval '1 day') RETURNING id",
    )
    .fetch_one(&db.pool)
    .await?;
    let settings = Settings {
        placement: "community".into(),
        menu_key: "calendar".into(),
        menu_label_en: "Calendar".into(),
        menu_label_pl: "Kalendarz".into(),
        title_en: "Editorial calendar".into(),
        ..Settings::default()
    };
    let start_page: Uuid = sqlx::query_scalar(
        "INSERT INTO pages (id, slug) VALUES (uuidv7(), 'getting-started')
         ON CONFLICT (slug) DO UPDATE SET slug=EXCLUDED.slug RETURNING id",
    )
    .fetch_one(&db.pool)
    .await?;
    // Exercise a page without an editorial source, regardless of seeded onboarding.
    sqlx::query("DELETE FROM editorial_pages WHERE page_id=$1")
        .bind(start_page)
        .execute(&db.pool)
        .await?;
    assert!(matches!(
        save(
            &db.pool,
            &auth,
            db.context,
            Kind::Pages,
            start_page,
            &Settings::default()
        )
        .await,
        Err(Error::Missing)
    ));
    assert!(matches!(
        save(&db.pool, &auth, db.context, Kind::News, draft, &settings).await,
        Err(Error::Unpublished)
    ));
    save(
        &db.pool,
        &auth,
        db.context,
        Kind::News,
        published,
        &settings,
    )
    .await?;
    let saved: (i64, String, i64) = sqlx::query_as(
        "SELECT revision,title_en,(SELECT count(*) FROM editorial_publication p WHERE p.document_id=d.document_id)
         FROM editorial_discovery d WHERE document_id=$1",
    )
    .bind(published)
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(saved, (1, "Editorial calendar".into(), 2));

    let duplicate_key = Settings {
        menu_position: 2,
        ..settings.clone()
    };
    assert!(matches!(
        save(
            &db.pool,
            &auth,
            db.context,
            Kind::News,
            second,
            &duplicate_key
        )
        .await,
        Err(Error::Duplicate)
    ));
    let duplicate_position = Settings {
        menu_key: "updates".into(),
        ..settings.clone()
    };
    assert!(matches!(
        save(
            &db.pool,
            &auth,
            db.context,
            Kind::News,
            second,
            &duplicate_position
        )
        .await,
        Err(Error::Duplicate)
    ));
    assert!(matches!(
        save(
            &db.pool,
            &auth,
            db.context,
            Kind::News,
            published,
            &settings
        )
        .await,
        Err(Error::Stale)
    ));

    sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(db.context.account)
        .execute(&db.pool)
        .await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='security_admin'")
        .bind(db.context.account)
        .execute(&db.pool)
        .await?;
    assert!(matches!(
        save(
            &db.pool,
            &auth,
            db.context,
            Kind::News,
            second,
            &Settings::default()
        )
        .await,
        Err(Error::Authorization(AuthorityError::Denied))
    ));
    let audit_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action='cms.discovery_saved'")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(audit_count, 1);
    sqlx::query("UPDATE news SET updated_at=clock_timestamp() WHERE id=$1")
        .bind(published)
        .execute(&db.pool)
        .await?;
    let paths: Vec<String> =
        sqlx::query_scalar("SELECT path FROM editorial_publication WHERE document_id=$1")
            .bind(published)
            .fetch_all(&db.pool)
            .await?;
    assert_eq!(paths, ["/en/news/calendar"]);
    assert_news_alias(&db.pool, db.context.account).await?;
    sqlx::query("UPDATE news SET published_at=now()-interval '2 days', translation_published_at=now()-interval '2 days', expires_at=now()-interval '1 day' WHERE id=$1")
        .bind(published)
        .execute(&db.pool)
        .await?;
    let visible: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM editorial_publication WHERE document_id=$1)",
    )
    .bind(published)
    .fetch_one(&db.pool)
    .await?;
    assert!(!visible);
    let faq_paths: Vec<String> =
        sqlx::query_scalar("SELECT path FROM editorial_publication WHERE kind='pages' AND slug='faq-account-access' ORDER BY path")
            .fetch_all(&db.pool)
            .await?;
    assert_eq!(
        faq_paths,
        ["/en/faq/account-access", "/pl/faq/account-access"]
    );
    sqlx::query("DELETE FROM news WHERE id=$1")
        .bind(published)
        .execute(&db.pool)
        .await?;
    let retained: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM editorial_discovery WHERE document_id=$1)")
            .bind(published)
            .fetch_one(&db.pool)
            .await?;
    assert!(!retained);
    db.close().await
}

async fn assert_news_alias(pool: &sqlx::PgPool, actor: Uuid) -> crate::last_wait_tests::TestResult {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode, header},
        middleware::from_fn_with_state,
    };
    use oteryn_web::{chrome::Shell, session::SessionLayer};
    use tower::ServiceExt;

    sqlx::query(
        "INSERT INTO announcements(publication_state,severity,starts_at,title,body,title_pl,body_pl,
                                   translation_published_at,translation_source_updated_at,created_by,updated_by)
         VALUES ('published','info',now()-interval '1 minute','English ticker','Service notice',
                 'Polski pasek','Ogłoszenie',now(),now(),$1,$1)"
    ).bind(actor).execute(pool).await?;
    let app = |login| {
        let mut registry = oteryn_ui::Registry::default();
        registry.login = login;
        crate::news::public_router(pool.clone())
            .layer(from_fn_with_state(
                pool.clone(),
                crate::announcements::banner,
            ))
            .layer(from_fn_with_state(
                Shell {
                    registry,
                    sessions: SessionLayer::new(pool.clone()),
                },
                super::shell,
            ))
    };
    let get = async |login, path: &str, cookie: &str, accept: &str| {
        let response = app(login)
            .oneshot(
                Request::get(path)
                    .header(header::COOKIE, cookie)
                    .header(header::ACCEPT_LANGUAGE, accept)
                    .header(header::ACCEPT, "text/html")
                    .body(Body::empty())?,
            )
            .await?;
        let (parts, body) = response.into_parts();
        let html = String::from_utf8(to_bytes(body, 200_000).await?.to_vec())?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>((parts, html))
    };
    for (cookie, accept) in [("portal_language=en", "pl"), ("", "en-GB")] {
        let (parts, html) = get(false, "/news/calendar", cookie, accept).await?;
        assert_eq!(parts.status, StatusCode::OK);
        assert_eq!(parts.headers[header::CONTENT_LANGUAGE], "en");
        assert!(html.contains("Editorial calendar"));
        assert!(html.contains("English ticker"));
        assert!(!html.contains("Polski pasek"));
    }
    let (parts, _) = get(false, "/news/calendar?lang=pl", "portal_language=en", "en").await?;
    assert_eq!(parts.status, StatusCode::NOT_FOUND);
    let (parts, html) = get(false, "/news/second?lang=pl", "portal_language=en", "en").await?;
    assert_eq!(parts.status, StatusCode::OK);
    assert_eq!(parts.headers[header::CONTENT_LANGUAGE], "pl");
    assert!(html.contains("Polski pasek"));
    assert!(!html.contains("English ticker"));
    for login in [false, true] {
        let (parts, html) = get(login, "/en/news/calendar/discussion", "", "en").await?;
        assert_eq!(parts.status, StatusCode::OK);
        assert_eq!(html.contains(r#"<p><a href="/en/login">"#), login);
    }
    Ok(())
}

#[tokio::test]
async fn faq_details_apply_saved_discovery_settings() -> crate::last_wait_tests::TestResult {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode, header},
        middleware::from_fn_with_state,
    };
    use oteryn_web::{chrome::Shell, session::SessionLayer};
    use tower::ServiceExt;

    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = crate::last_wait_tests::TestDb::open().await?;
    let document = sqlx::query_scalar("SELECT id FROM pages WHERE slug='faq-account-access'")
        .fetch_one(&db.pool)
        .await?;
    let auth = Authorizer::new(db.pool.clone(), PortalIdentity::configured(db.pool.clone()));
    save(
        &db.pool,
        &auth,
        db.context,
        Kind::Pages,
        document,
        &Settings {
            title_en: "Account access FAQ".into(),
            title_pl: "FAQ o dostępie do konta".into(),
            indexing: "noindex".into(),
            placement: "community".into(),
            menu_key: "access-help".into(),
            menu_label_en: "Access help".into(),
            menu_label_pl: "Pomoc w dostępie".into(),
            ..Settings::default()
        },
    )
    .await?;

    let app = crate::pages::router(db.pool.clone()).layer(from_fn_with_state(
        Shell {
            registry: oteryn_ui::Registry::default(),
            sessions: SessionLayer::new(db.pool.clone()),
        },
        super::shell,
    ));
    let get = async |path: &str| {
        let request = Request::get(path)
            .header(header::ACCEPT, "text/html")
            .body(Body::empty())?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(app.clone().oneshot(request).await?)
    };
    for (lang, alternate_lang, title, menu_label) in [
        ("en", "pl", "Account access FAQ", "Access help"),
        ("pl", "en", "FAQ o dostępie do konta", "Pomoc w dostępie"),
    ] {
        let path = format!("/{lang}/faq/account-access");
        let alias = get(&format!("/{lang}/pages/faq-account-access")).await?;
        assert_eq!(alias.status(), StatusCode::OK);
        let alias = String::from_utf8(to_bytes(alias.into_body(), 100_000).await?.to_vec())?;
        assert!(
            alias
                .split_once(r#"<link rel="canonical" href=""#)
                .and_then(|(_, tail)| tail.split_once('"'))
                .is_some_and(|(href, _)| href.ends_with(&path))
        );
        let response = get(&path).await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-robots-tag"], "noindex");
        let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
        assert!(html.contains(&format!("<title>{title}</title>")));
        assert!(html.contains(menu_label));
        // HEAD describes the decorated GET document, editorial menu included.
        let head = app
            .clone()
            .oneshot(
                Request::head(&path)
                    .header(header::ACCEPT, "text/html")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(head.status(), StatusCode::OK);
        assert_eq!(
            head.headers()[header::CONTENT_LENGTH],
            html.len().to_string()
        );
        assert!(to_bytes(head.into_body(), 100_000).await?.is_empty());
        let link_ends_with = |prefix: &str, suffix: &str| {
            html.split_once(prefix)
                .and_then(|(_, tail)| tail.split_once('"'))
                .is_some_and(|(href, _)| href.ends_with(suffix))
        };
        assert!(link_ends_with(r#"<link rel="canonical" href=""#, &path));
        assert!(link_ends_with(
            &format!(r#"<link rel="alternate" hreflang="{alternate_lang}" href=""#),
            &format!("/{alternate_lang}/faq/account-access"),
        ));
    }
    for path in ["/en/faq/account%2Faccess", "/pl/faq/no-such-answer"] {
        let response = get(path).await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
        assert!(!html.contains(r#"<link rel="canonical""#));
        assert!(!html.contains("Account access FAQ"));
    }
    db.close().await
}

#[tokio::test]
async fn sitemap_splits_large_catalogues() -> crate::last_wait_tests::TestResult {
    use oteryn_web::seo::EditorialSitemap;

    if std::env::var_os("PORTAL_TEST_DATABASE_URL").is_none() {
        return Ok(());
    }
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = crate::last_wait_tests::TestDb::open().await?;
    let seeded: i64 =
        sqlx::query_scalar("SELECT count(DISTINCT (kind, document_id)) FROM editorial_publication")
            .fetch_one(&db.pool)
            .await?;
    assert!(seeded < 1_000);
    sqlx::query(
        "INSERT INTO news(slug,title,body,published_at)
         SELECT 'discovery-' || n, 'News', 'Body', now() FROM generate_series($1,1001::bigint) n",
    )
    .bind(seeded + 1)
    .execute(&db.pool)
    .await?;
    assert!(matches!(
        super::public::sitemap(&db.pool, None).await,
        Ok(EditorialSitemap::Index(2))
    ));
    let first = super::public::sitemap(&db.pool, Some(1)).await;
    let second = super::public::sitemap(&db.pool, Some(2)).await;
    match (first, second) {
        (
            Ok(EditorialSitemap::Pages {
                rows: first,
                include_static: true,
            }),
            Ok(EditorialSitemap::Pages {
                rows: second,
                include_static: false,
            }),
        ) => {
            assert_eq!(first.len(), 1_000);
            assert_eq!(second.len(), 1);
            assert!(first.iter().all(|row| row.en != second[0].en));
        }
        result => return Err(format!("unexpected sitemap documents: {result:?}").into()),
    }
    db.close().await
}

#[tokio::test]
async fn faq_search_and_sitemap_follow_publication() -> crate::last_wait_tests::TestResult {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use oteryn_web::{search, seo::EditorialSitemap};
    use tower::ServiceExt;
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = crate::last_wait_tests::TestDb::open().await?;
    let app = search::routes(search::SearchState {
        pool: db.pool.clone(),
        world: None,
        characters: None,
    });
    let id: Uuid = sqlx::query_scalar("SELECT id FROM pages WHERE slug='faq-account-access'")
        .fetch_one(&db.pool)
        .await?;
    sqlx::query("UPDATE editorial_pages SET title='Discoverycheck' WHERE page_id=$1")
        .bind(id)
        .execute(&db.pool)
        .await?;
    for (en, pl) in [(true, true), (true, false), (false, false)] {
        if !en {
            sqlx::query(
                "UPDATE editorial_pages SET published_at=NULL WHERE page_id=$1 AND locale='en'",
            )
            .bind(id)
            .execute(&db.pool)
            .await?;
        } else if !pl {
            sqlx::query("UPDATE editorial_pages SET revision=nextval('editorial_page_revision_seq') WHERE page_id=$1 AND locale='en'").bind(id).execute(&db.pool).await?;
        }
        let Ok(EditorialSitemap::Pages { rows, .. }) = super::public::sitemap(&db.pool, None).await
        else {
            return Err("expected sitemap pages".into());
        };
        for (lang, visible) in [("en", en), ("pl", pl)] {
            let path = format!("/{lang}/faq/account-access");
            let mut req = Request::get(format!("/{lang}/search?q=discoverycheck&kind=pages"))
                .body(Body::empty())?;
            req.extensions_mut()
                .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                    [192, 0, 2, 17],
                    1234,
                ))));
            let response = app.clone().oneshot(req).await?;
            assert_eq!(response.status(), StatusCode::OK);
            let html = String::from_utf8(to_bytes(response.into_body(), 100000).await?.to_vec())?;
            assert_eq!(html.contains(&path), visible);
            assert!(!html.contains("/pages/faq-account-access"));
            assert_eq!(
                rows.iter()
                    .any(|r| r.en.as_ref() == Some(&path) || r.pl.as_ref() == Some(&path)),
                visible
            );
        }
    }
    db.close().await
}
