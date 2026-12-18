use super::*;
use axum::{
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::Request,
};
use tower::ServiceExt;
type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn validates_queries_and_encodes_destinations() {
    for query in ["x", "bad\nquery", &"x".repeat(81)] {
        assert!(
            Filters {
                q: query.into(),
                ..Filters::default()
            }
            .validate()
            .is_err()
        );
    }
    for (kind, page) in [("unknown", 1), ("news", 0), ("news", 1001)] {
        assert!(
            Filters {
                q: "dragon".into(),
                kind: kind.into(),
                page: Some(page)
            }
            .validate()
            .is_err()
        );
    }
    let mut f = Filters {
        q: "  dragon   sword  ".into(),
        ..Filters::default()
    };
    assert!(f.validate().is_ok());
    assert_eq!(f.q, "dragon sword");
    f.kind = "characters".into();
    f.q = "  Élodie   Hero  ".into();
    assert!(f.validate().is_ok());
    assert_eq!(f.q, "Élodie   Hero");
    assert_eq!(segment("a/b?<"), "a%2Fb%3F%3C");
    assert_eq!(
        destination("pl", "pages", "terms-of-service"),
        "/pl/legal/terms"
    );
    assert_eq!(
        destination("en", "wiki", "dragon"),
        "/en/wiki/articles/dragon"
    );
}
struct Database {
    pool: PgPool,
    admin: PgPool,
    schema: String,
}
impl Database {
    async fn new() -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIPPED search PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(None);
        };
        let admin = oteryn_db::lazy_pool(&url)?;
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(|_| "random failed")?;
        let schema = format!(
            "search_{}",
            random
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        );
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let path = schema.clone();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(3)
            .after_connect(move |conn, _| {
                let path = path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path',$1 || ',pg_catalog',false)")
                        .bind(path)
                        .execute(conn)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        oteryn_db::migrate(&pool).await?;
        crate::rate_clock::install(&pool).await?;
        Ok(Some(Self {
            pool,
            admin,
            schema,
        }))
    }
    async fn close(self) -> TestResult {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema).await?;
        self.admin.close().await;
        Ok(())
    }
}
fn filters(q: &str) -> Filters {
    Filters {
        q: q.into(),
        ..Filters::default()
    }
}
async fn get(app: Router, path: &str) -> Result<(StatusCode, String), Box<dyn std::error::Error>> {
    let mut request = Request::get(path).body(Body::empty())?;
    request.extensions_mut().insert(ConnectInfo(
        "127.0.0.1:42148".parse::<std::net::SocketAddr>()?,
    ));
    let response = app.oneshot(request).await?;
    let status = response.status();
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    Ok((
        status,
        String::from_utf8(to_bytes(response.into_body(), 1024 * 1024).await?.to_vec())?,
    ))
}
#[tokio::test]
async fn postgres_publication_translation_and_full_text() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    sqlx::raw_sql("INSERT INTO news(slug,title,body,published_at,title_pl,body_pl,translation_published_at,translation_source_updated_at) VALUES ('dragon-news','Dragon news','sword',now(),'Smocze wieści','miecz',now(),now()),('hidden-news','Dragon secret','hidden',NULL,NULL,NULL,NULL,NULL),('future-news','Dragon future','hidden',now()+interval '1 day',NULL,NULL,NULL,NULL)").execute(&db.pool).await?;
    let rows = editorial(&db.pool, "en", &filters("dragon")).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].title, "Dragon news");
    assert_eq!(
        editorial(&db.pool, "pl", &filters("smocze")).await?.len(),
        1
    );
    sqlx::raw_sql("UPDATE news SET updated_at=now()+interval '1 second' WHERE slug='dragon-news'")
        .execute(&db.pool)
        .await?;
    assert!(
        editorial(&db.pool, "pl", &filters("smocze"))
            .await
            .map_err(|_| "world search failed")?
            .is_empty()
    );
    assert!(
        editorial(&db.pool, "en", &filters("' OR true --"))
            .await
            .map_err(|_| "world search failed")?
            .is_empty()
    );
    sqlx::raw_sql("INSERT INTO pages(id,slug) VALUES (uuidv7(),'dragon-page'); INSERT INTO editorial_pages(page_id,locale,title,body,published_at) SELECT id,'en','Dragon page','page body',now() FROM pages WHERE slug='dragon-page'").execute(&db.pool).await?;
    sqlx::raw_sql("INSERT INTO events(id,status,starts_at,ends_at,created_by,updated_by,published_by) VALUES ('00000000-0000-0000-0000-000000000048','published',now(),now()+interval '1 hour',uuidv7(),uuidv7(),uuidv7()); INSERT INTO event_translations(event_id,locale,title,slug,summary,body) VALUES ('00000000-0000-0000-0000-000000000048','en','Dragon event','dragon-event','summary','body')").execute(&db.pool).await?;
    sqlx::raw_sql("INSERT INTO wiki_guides(id,status,published_at) VALUES ('00000000-0000-0000-0000-000000000048','published',now()); INSERT INTO wiki_revisions(id,guide_id,version,locale,title,slug,summary,markdown,editor,change_note) VALUES (uuidv7(),'00000000-0000-0000-0000-000000000048',1,'en','Dragon guide','dragon-guide','summary','body',uuidv7(),'created')").execute(&db.pool).await?;
    assert_eq!(
        editorial(&db.pool, "en", &filters("dragon")).await?.len(),
        4
    );
    sqlx::raw_sql("UPDATE events SET status='archived'; UPDATE editorial_pages SET published_at=NULL WHERE page_id=(SELECT id FROM pages WHERE slug='dragon-page'); UPDATE wiki_guides SET status='archived',published_at=NULL").execute(&db.pool).await?;
    assert_eq!(
        editorial(&db.pool, "en", &filters("dragon")).await?.len(),
        1
    );
    db.close().await
}

#[tokio::test]
async fn postgres_editorial_search_respects_publication_windows() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    sqlx::raw_sql(
        "INSERT INTO news(slug,title,body,published_at,title_pl,body_pl,
                          translation_published_at,translation_source_updated_at,expires_at)
         SELECT slug,'Atlas news','English edition',now()+starts_in,
                'Atlas aktualności','Polska wersja',now()+starts_in,now(),now()+ends_in
         FROM (VALUES
             ('live-news',interval '-1 hour',interval '1 hour'),
             ('evergreen-news',interval '-1 hour',NULL),
             ('expired-news',interval '-2 hours',interval '-1 hour'),
             ('future-news',interval '1 hour',interval '2 hours')
         ) AS windows(slug,starts_in,ends_in);

         INSERT INTO pages(id,slug)
         SELECT uuidv7(),slug FROM (VALUES
             ('live-page'),('evergreen-page'),('expired-page'),
             ('future-page'),('source-expired-page'),('translation-expired-page')
         ) AS fixtures(slug);

         INSERT INTO editorial_pages(page_id,locale,title,body,published_at,expires_at)
         SELECT p.id,locale,'Atlas page','Editorial edition',
                now()+starts_in,now()+ends_in
         FROM (VALUES
             ('live-page','en',interval '-1 hour',interval '1 hour'),
             ('live-page','pl',interval '-1 hour',interval '1 hour'),
             ('evergreen-page','en',interval '-1 hour',NULL),
             ('evergreen-page','pl',interval '-1 hour',NULL),
             ('expired-page','en',interval '-2 hours',interval '-1 hour'),
             ('expired-page','pl',interval '-2 hours',interval '-1 hour'),
             ('future-page','en',interval '1 hour',interval '2 hours'),
             ('future-page','pl',interval '-1 hour',interval '2 hours'),
             ('source-expired-page','en',interval '-2 hours',interval '-1 hour'),
             ('source-expired-page','pl',interval '-2 hours',interval '1 hour'),
             ('translation-expired-page','en',interval '-2 hours',interval '1 hour'),
             ('translation-expired-page','pl',interval '-2 hours',interval '-1 hour')
         ) AS windows(slug,locale,starts_in,ends_in)
         JOIN pages p USING (slug);

         UPDATE editorial_pages target SET source_revision=source.revision
         FROM editorial_pages source
         WHERE target.page_id=source.page_id AND target.locale='pl' AND source.locale='en'",
    )
    .execute(&db.pool)
    .await?;
    let app = routes(SearchState {
        pool: db.pool.clone(),
        world: None,
        characters: None,
    });
    let (en_status, en) = get(app.clone(), "/en/search?q=atlas").await?;
    let (pl_status, pl) = get(app, "/pl/search?q=atlas").await?;
    db.close().await?;

    assert_eq!(en_status, StatusCode::OK);
    assert_eq!(pl_status, StatusCode::OK);
    for (locale, html) in [("en", &en), ("pl", &pl)] {
        for path in [
            "news/live-news",
            "news/evergreen-news",
            "pages/live-page",
            "pages/evergreen-page",
        ] {
            assert!(html.contains(&format!("/{locale}/{path}\"")), "{path}");
        }
        for path in [
            "news/expired-news",
            "news/future-news",
            "pages/expired-page",
            "pages/future-page",
            "pages/source-expired-page",
        ] {
            assert!(!html.contains(&format!("/{locale}/{path}\"")), "{path}");
        }
    }
    assert!(en.contains("/en/pages/translation-expired-page\""));
    assert!(!pl.contains("/pl/pages/translation-expired-page\""));
    Ok(())
}

#[tokio::test]
async fn postgres_search_offers_only_configured_providers() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let provider = |kind: &'static str, path: &'static str| -> Provider {
        Arc::new(move |lang, query, _| {
            Box::pin(async move {
                Ok(vec![Hit {
                    title: query,
                    href: format!("/{lang}/{path}"),
                    kind: kind.into(),
                }])
            })
        })
    };
    for (world, characters) in [(false, false), (true, false), (false, true), (true, true)] {
        let app = routes(SearchState {
            pool: db.pool.clone(),
            world: world.then(|| provider("world", "wiki/items/dragon")),
            characters: characters.then(|| provider("characters", "characters/dragon")),
        });
        for (lang, world_label, character_label) in [
            ("en", "World entities", "Characters"),
            ("pl", "Encje świata", "Postacie"),
        ] {
            let (status, html) = get(app.clone(), &format!("/{lang}/search")).await?;
            assert_eq!(status, StatusCode::OK);
            for kind in ["", "news", "pages", "events", "wiki"] {
                assert!(html.contains(&format!("<option value=\"{kind}\"")));
            }
            for (enabled, kind, label, path) in [
                (world, "world", world_label, "wiki/items/dragon"),
                (
                    characters,
                    "characters",
                    character_label,
                    "characters/dragon",
                ),
            ] {
                assert_eq!(
                    html.contains(&format!("<option value=\"{kind}\">{label}</option>")),
                    enabled,
                    "{lang} search option for {kind}"
                );
                let (status, html) =
                    get(app.clone(), &format!("/{lang}/search?q=dragon&kind={kind}")).await?;
                if enabled {
                    assert_eq!(status, StatusCode::OK);
                    assert!(html.contains(&format!("<option value=\"{kind}\" selected>")));
                    assert!(html.contains(&format!("href=\"/{lang}/{path}\"")));
                } else {
                    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
                    assert!(!html.contains(&format!("<option value=\"{kind}\"")));
                    assert!(!html.contains(&format!("href=\"/{lang}/{path}\"")));
                }
            }
        }
    }
    db.close().await
}

#[tokio::test]
async fn postgres_http_success_refusal_bad_input_and_escaping() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    sqlx::raw_sql("INSERT INTO news(slug,title,body,published_at) VALUES ('dragon','<script>dragon</script>','dragon body',now())").execute(&db.pool).await?;
    let app = routes(SearchState {
        pool: db.pool.clone(),
        world: None,
        characters: None,
    });
    let (status, html) = get(app.clone(), "/en/search?q=dragon").await?;
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.contains("&lt;script&gt;") || html.contains("&#60;script&#62;"),
        "{html}"
    );
    assert!(!html.contains("<script>"));
    assert!(!html.contains(r#"<option value="world""#));
    let world = routes(SearchState {
        pool: db.pool.clone(),
        world: Some(Arc::new(|_, _, _| Box::pin(async { Ok(Vec::new()) }))),
        characters: None,
    });
    let (status, html) = get(world, "/pl/search?q=smok&kind=world").await?;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains(r#"<option value="world" selected"#));
    assert_eq!(
        get(app.clone(), "/en/search?q=x").await?.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        get(app.clone(), "/pl/search?q=dragon&kind=characters")
            .await?
            .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    for malformed in ["%FF", "%C3%28", "%XZ"] {
        let path = format!("/en/search?q={malformed}&kind=characters");
        assert_eq!(
            get(app.clone(), &path).await?.0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    assert_eq!(
        get(app.clone(), "/en/search?q=dragon&kind=world").await?.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        get(app, "/en/search?q=dragon&page=bad").await?.0,
        StatusCode::BAD_REQUEST
    );
    db.close().await
}
#[tokio::test]
async fn postgres_character_filter_follows_provider_availability() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let provider: Provider = Arc::new(|lang, name, page| {
        assert_eq!(name, "Alice");
        assert_eq!(page, 1);
        Box::pin(async move {
            Ok(vec![Hit {
                title: name,
                href: format!("/{lang}/characters/Alice"),
                kind: "characters".into(),
            }])
        })
    });
    for lang in ["en", "pl"] {
        let off = routes(SearchState {
            pool: db.pool.clone(),
            world: None,
            characters: None,
        });
        let path = format!("/{lang}/search");
        let (status, html) = get(off.clone(), &path).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(!html.contains(r#"<option value="characters""#));

        let path = format!("{path}?q=Alice&kind=characters");
        let (status, html) = get(off, &path).await?;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(!html.contains(r#"<option value="characters""#));

        let on = routes(SearchState {
            pool: db.pool.clone(),
            world: None,
            characters: Some(provider.clone()),
        });
        let (status, html) = get(on, &path).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains(r#"<option value="characters" selected"#));
        assert!(html.contains(&format!("href=\"/{lang}/characters/Alice\"")));
    }
    db.close().await
}

#[tokio::test]
async fn postgres_world_candidates_require_current_public_api_allow() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    sqlx::raw_sql("INSERT INTO world_versions(id,source_commit,status) VALUES ('00000000-0000-0000-0000-000000000048',repeat('a',40),'ready'); UPDATE world_active_version SET version_id='00000000-0000-0000-0000-000000000048'; INSERT INTO world_entities(version_id,kind,key,data,publishable) VALUES ('00000000-0000-0000-0000-000000000048','Item','dragon-sword','{}',true); INSERT INTO world_visibility(kind,key,allowed) VALUES ('Item','dragon-sword',true)").execute(&db.pool).await?;
    let allow: WorldReader = Arc::new(|_, key| Box::pin(async move { Ok(Some(key)) }));
    assert_eq!(
        world_search(&db.pool, "en", "dragon", 1, allow.clone())
            .await
            .map_err(|_| "world search failed")?
            .len(),
        1
    );
    let deny: WorldReader = Arc::new(|_, _| Box::pin(async { Ok(None) }));
    assert!(
        world_search(&db.pool, "en", "dragon", 1, deny)
            .await
            .map_err(|_| "world search failed")?
            .is_empty()
    );
    sqlx::raw_sql("UPDATE world_visibility SET allowed=false")
        .execute(&db.pool)
        .await?;
    assert!(
        world_search(&db.pool, "en", "dragon", 1, allow)
            .await
            .map_err(|_| "world search failed")?
            .is_empty()
    );
    db.close().await
}

#[tokio::test]
async fn postgres_pagination_and_shared_search_abuse_boundary() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    sqlx::query("INSERT INTO news(slug,title,body,published_at) SELECT 'dragon-' || i,'Dragon ' || i,'body',now() FROM generate_series(1,25) i").execute(&db.pool).await?;
    let first = editorial(&db.pool, "en", &filters("dragon")).await?;
    assert_eq!(first.len(), 21);
    let second = editorial(
        &db.pool,
        "en",
        &Filters {
            page: Some(2),
            ..filters("dragon")
        },
    )
    .await?;
    assert_eq!(second.len(), 5);
    assert!(
        !first[..20]
            .iter()
            .any(|a| second.iter().any(|b| a.href == b.href))
    );
    let app = routes(SearchState {
        pool: db.pool.clone(),
        world: None,
        characters: None,
    });
    for _ in 0..30 {
        assert_eq!(
            get(app.clone(), "/en/search?q=dragon").await?.0,
            StatusCode::OK
        );
    }
    assert_eq!(
        get(app, "/en/search?q=dragon").await?.0,
        StatusCode::TOO_MANY_REQUESTS
    );
    db.close().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Chromium and PORTAL_BROWSER_MODULES with browser dependencies"]
async fn postgres_browser_search_keyboard_and_accessibility() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    sqlx::query("INSERT INTO news(slug,title,body,published_at,title_pl,body_pl,translation_published_at,translation_source_updated_at) VALUES ('dragon','Dragon <test>','dragon',now(),'Dragon <test>','dragon',now(),now())").execute(&db.pool).await?;
    async fn shell_fixture(
        axum::extract::Path(lang): axum::extract::Path<String>,
    ) -> axum::response::Response {
        let mut registry = oteryn_ui::Registry::default();
        registry.login = true;
        registry.registration = true;
        registry.account = true;
        registry.section(
            true,
            "server",
            "shell-server",
            "server-information",
            oteryn_ui::Group::World,
            true,
        );
        registry.section(
            true,
            "shop",
            "shell-shop",
            "shop",
            oteryn_ui::Group::Play,
            false,
        );
        registry.section(
            true,
            "online",
            "shell-online",
            "online",
            oteryn_ui::Group::Community,
            false,
        );
        registry.section(
            true,
            "security",
            "shell-account-security",
            "password/change",
            oteryn_ui::Group::Account,
            false,
        );
        let chrome = registry.chrome(
            &lang,
            &format!("/{lang}/search"),
            oteryn_ui::Account::Anonymous,
        );
        oteryn_ui::error(&chrome, StatusCode::SERVICE_UNAVAILABLE)
    }
    async fn headless_fixture(
        axum::extract::Path(lang): axum::extract::Path<String>,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;
        let chrome = oteryn_ui::Registry::default().chrome(
            &lang,
            &format!("/{lang}/"),
            oteryn_ui::Account::Anonymous,
        );
        let Some((header, footer)) = oteryn_ui::shell_parts(&chrome) else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        let raw = format!(
            "<!doctype html><html lang=\"{lang}\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>Headless</title><main id=\"main\">Headless</main></html>"
        );
        match crate::chrome::inject(&raw, &header, &footer) {
            Some(html) => axum::response::Html(html).into_response(),
            None => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        }
    }
    let app = routes(SearchState {
        pool: db.pool.clone(),
        world: None,
        characters: None,
    })
    .route("/browser-shell/{lang}", axum::routing::get(shell_fixture))
    .route(
        "/browser-headless/{lang}",
        axum::routing::get(headless_fixture),
    )
    .nest_service(
        "/static",
        tower_http::services::ServeDir::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../static")),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
    });
    let result = tokio::task::spawn_blocking(move || {
        std::process::Command::new(
            std::env::var("PORTAL_BROWSER_NODE").unwrap_or_else(|_| "node".into()),
        )
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/search/browser.cjs"
        ))
        .env("PORTAL_BROWSER_URL", format!("http://{address}"))
        .status()
    })
    .await?;
    server.abort();
    db.close().await?;
    assert!(result?.success());
    Ok(())
}

#[tokio::test]
async fn postgres_reserved_page_destinations() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    sqlx::raw_sql(
        "INSERT INTO pages(id,slug) VALUES(uuidv7(),'support'),(uuidv7(),'getting-started')
         ON CONFLICT (slug) DO NOTHING;
         INSERT INTO editorial_pages(page_id,locale,title,body,published_at)
         SELECT id,'en','Dragon help','help body',now() FROM pages
         WHERE slug IN ('support','getting-started')
         ON CONFLICT (page_id,locale) DO UPDATE SET
             title=EXCLUDED.title,body=EXCLUDED.body,published_at=EXCLUDED.published_at",
    )
    .execute(&db.pool)
    .await?;
    let hits = editorial(&db.pool, "en", &filters("dragon")).await?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].href, "/en/support");
    db.close().await
}

#[tokio::test]
async fn postgres_world_visible_pagination() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    sqlx::raw_sql("INSERT INTO world_versions(id,source_commit,status) VALUES ('00000000-0000-0000-0000-000000000049',repeat('a',40),'ready'); UPDATE world_active_version SET version_id='00000000-0000-0000-0000-000000000049'; INSERT INTO world_entities(version_id,kind,key,data,publishable) SELECT '00000000-0000-0000-0000-000000000049','Item','dragon-' || lpad(n::text,2,'0'),'{}',true FROM generate_series(1,22) n; INSERT INTO world_visibility(kind,key,allowed) SELECT kind,key,true FROM world_entities").execute(&db.pool).await?;
    let reader: WorldReader =
        Arc::new(|_, key| Box::pin(async move { Ok((key != "dragon-01").then_some(key)) }));
    let first = world_search(&db.pool, "en", "dragon", 1, reader.clone())
        .await
        .map_err(|_| "search failed")?;
    assert_eq!(first.len(), 21);
    let second = world_search(&db.pool, "en", "dragon", 2, reader)
        .await
        .map_err(|_| "search failed")?;
    assert_eq!(second.len(), 1);
    assert!(second[0].href.ends_with("dragon-22"));
    db.close().await
}

#[tokio::test]
async fn postgres_search_locale_link_replays_validated_provider_filters() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let provider: Provider = Arc::new(|lang, q, page| {
        Box::pin(async move {
            assert_eq!(q, "żółć & ogień");
            assert_eq!(page, 3);
            Ok(vec![Hit {
                title: format!("{lang} result"),
                href: format!("/{lang}/wiki/items/visible"),
                kind: "world".into(),
            }])
        })
    });
    let app = routes(SearchState {
        pool: db.pool.clone(),
        world: Some(provider),
        characters: None,
    })
    .layer(axum::middleware::from_fn_with_state(
        crate::chrome::Shell {
            registry: oteryn_ui::Registry::default(),
            sessions: crate::session::SessionLayer::new(db.pool.clone()),
        },
        crate::chrome::middleware,
    ));
    for (lang, other) in [("pl", "en"), ("en", "pl")] {
        let url = format!(
            "/{lang}/search?q=++%C5%BC%C3%B3%C5%82%C4%87++%26+ogie%C5%84&kind=world&page=3"
        );
        let (status, body) = get(app.clone(), &url).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains(&format!("{lang} result")));
        let link =
            format!("/{other}/search?q=%C5%BC%C3%B3%C5%82%C4%87+%26+ogie%C5%84&kind=world&page=3");
        let footer = body
            .split_once("class=\"foot-langs\"")
            .ok_or("language menu")?
            .1;
        assert!(
            footer.contains(&format!(
                "href=\"{}\" lang=\"{other}\"",
                link.replace('&', "&#38;")
            )),
            "{footer}"
        );
        let (status, body) = get(app.clone(), &link).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains(&format!("{other} result")));
    }
    db.close().await
}
