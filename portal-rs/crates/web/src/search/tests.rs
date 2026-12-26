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
            .validate(false)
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
            .validate(false)
            .is_err()
        );
    }
    let mut f = Filters {
        q: "  dragon   sword  ".into(),
        ..Filters::default()
    };
    assert!(f.validate(false).is_ok());
    assert_eq!(f.q, "dragon sword");
    f.q = "  Élodie   Hero  ".into();
    assert!(f.validate(true).is_ok());
    assert_eq!(f.q, "Élodie   Hero");
    f.kind = "characters".into();
    f.q = "  Élodie   Hero  ".into();
    assert!(f.validate(false).is_ok());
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
    let mut request = Request::get(path)
        .header(header::ACCEPT, "text/html")
        .body(Body::empty())?;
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
    let version: sqlx::types::Uuid = sqlx::query_scalar(
        "INSERT INTO world_versions (id,source_commit,status) VALUES (uuidv7(),repeat('a',40),'ready') RETURNING id",
    )
    .fetch_one(&db.pool)
    .await?;
    sqlx::query("INSERT INTO world_entities (version_id,kind,key,data,publishable) VALUES ($1,'Item','dragon','{}',true)")
        .bind(version)
        .execute(&db.pool)
        .await?;
    sqlx::query("INSERT INTO world_visibility (kind,key,allowed) VALUES ('Item','dragon',true)")
        .execute(&db.pool)
        .await?;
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
            world: world.then(|| WorldProvider {
                selection: Arc::new(move || Box::pin(async move { Ok(Some(version.to_string())) })),
                reader: Arc::new(|_, _, key| Box::pin(async move { Ok(Some(key)) })),
            }),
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
async fn postgres_disabled_search_requires_explicit_scope_change() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    sqlx::query(
        "INSERT INTO news(slug,title,body,published_at,title_pl,body_pl,
                          translation_published_at,translation_source_updated_at)
         VALUES ('dragon','Dragon news','body',now(),'Dragon wiadomości','body',now(),now())",
    )
    .execute(&db.pool)
    .await?;
    let app = routes(SearchState {
        pool: db.pool.clone(),
        world: None,
        characters: None,
    })
    .layer(axum::middleware::from_fn_with_state(
        crate::chrome::Shell {
            registry: oteryn_ui::Registry::default(),
            sessions: crate::session::SessionLayer::new(db.pool.clone()),
        },
        crate::chrome::middleware,
    ));
    for (path, lang, world, characters, disabled) in [
        (
            "/en/search",
            "en",
            "World entities",
            "Characters",
            "unavailable",
        ),
        (
            "/pl/search",
            "pl",
            "Encje świata",
            "Postacie",
            "niedostępne",
        ),
        ("/search", "pl", "Encje świata", "Postacie", "niedostępne"),
    ] {
        for (kind, q, label) in [("world", "dragon", world), ("characters", "x", characters)] {
            let url = format!("{path}?q={q}&kind={kind}");
            for request in [&url, &format!("{path}?kind={kind}")] {
                let (status, html) = get(app.clone(), request).await?;
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
                assert!(
                    html.contains("id=\"kind\" name=\"kind\" required>"),
                    "{html}"
                );
                assert!(html.contains(&format!(
                    "<option value=\"\" disabled selected>{label} ({disabled})</option>"
                )));
                assert!(html.contains("<option value=\"editorial\">"));
                assert!(html.contains(&format!("action=\"/{lang}/search\"")));
                assert!(!html.contains(&format!("<option value=\"{kind}\"")));
                assert!(!html.contains(&format!("/{lang}/news/dragon")));
            }
            let (status, html) = get(app.clone(), &url).await?;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert!(html.contains(&format!("value=\"{q}\"")));
        }
        let (status, html) = get(
            app.clone(),
            &format!("/{lang}/search?q=dragon&kind=editorial"),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains(&format!("/{lang}/news/dragon")));
        assert_eq!(
            get(app.clone(), &format!("/{lang}/search?q=x&kind=editorial"))
                .await?
                .0,
            StatusCode::BAD_REQUEST
        );
    }
    let mut request = Request::get("/en/search?q=dragon&kind=world")
        .header(header::ACCEPT, "application/json")
        .body(Body::empty())?;
    request.extensions_mut().insert(ConnectInfo(
        "127.0.0.1:42148".parse::<std::net::SocketAddr>()?,
    ));
    let response = app.oneshot(request).await?;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    let payload: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 1024).await?)?;
    assert_eq!(payload["status"], 503);
    db.close().await
}

#[tokio::test]
async fn postgres_unavailable_configured_search_keeps_retry_scope() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    let unavailable: Provider =
        Arc::new(|_, _, _| Box::pin(async { Err(StatusCode::SERVICE_UNAVAILABLE) }));
    let app = routes(SearchState {
        pool: db.pool.clone(),
        world: Some(WorldProvider {
            selection: Arc::new(|| Box::pin(async { Err(StatusCode::SERVICE_UNAVAILABLE) })),
            reader: Arc::new(|_, _, _| Box::pin(async { Ok(None) })),
        }),
        characters: Some(unavailable),
    });
    for (lang, retry) in [
        ("en", "Try again later."),
        ("pl", "Spróbuj ponownie później."),
    ] {
        for (kind, q) in [("world", "dragon"), ("characters", "x")] {
            let url = format!("/{lang}/search?q={q}&kind={kind}");
            for _ in 0..2 {
                let (status, html) = get(app.clone(), &url).await?;
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
                assert!(html.contains(&format!("<option value=\"{kind}\" selected>")));
                assert!(html.contains(&format!("value=\"{q}\"")));
                assert!(html.contains(retry));
            }
        }
    }
    db.close().await
}

#[tokio::test]
async fn postgres_world_search_matches_and_renders_public_presentation() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    sqlx::raw_sql(
        "INSERT INTO world_versions(id,source_commit,status)
         VALUES ('00000000-0000-0000-0000-000000000050',repeat('a',40),'ready');
         UPDATE world_active_version SET version_id='00000000-0000-0000-0000-000000000050'",
    )
    .execute(&db.pool)
    .await?;
    let data = serde_json::json!({
        "definition": {
            "semantics": {"presentation": {"state": "KNOWN", "value": {
                "name": {"state": "KNOWN", "value": "Szafirowy Talizman"}
            }}}
        }
    });
    let mut unknown = data.clone();
    unknown["definition"]["semantics"]["presentation"]["value"]["name"]["state"] = "UNKNOWN".into();
    let mut malformed = data.clone();
    malformed["definition"]["semantics"]["presentation"]["value"]["name"]["value"] =
        "Szafirowy\u{0085}Talizman".into();
    let mut localized = data.clone();
    localized["definition"]["names"] = serde_json::json!({"en":"Ivory Token","pl":""});
    localized["definition"]["display_name"] = "Shadowed Name".into();
    let legacy = serde_json::json!({
        "authoring": {"profile": {"details": {"display_name": ""}}},
        "names": {"pl": 42},
        "display_name": "",
        "name": "Bronze Emblem"
    });
    for (key, data, allowed) in [
        ("native-01", data.clone(), true),
        ("native-02", unknown, true),
        ("native-03", data, false),
        ("native-04", malformed, true),
        ("legacy-01", localized, true),
        ("legacy-02", legacy, true),
    ] {
        sqlx::query(
            "INSERT INTO world_entities(version_id,kind,key,data,publishable)
             SELECT version_id,'Item',$1,$2,true FROM world_active_version",
        )
        .bind(key)
        .bind(data)
        .execute(&db.pool)
        .await?;
        sqlx::query("INSERT INTO world_visibility(kind,key,allowed) VALUES ('Item',$1,$2)")
            .bind(key)
            .bind(allowed)
            .execute(&db.pool)
            .await?;
    }
    let selection_pool = db.pool.clone();
    let read_pool = db.pool.clone();
    let world = WorldProvider {
        selection: Arc::new(move || {
            let pool = selection_pool.clone();
            Box::pin(async move {
                sqlx::query_scalar("SELECT version_id::text FROM world_active_version")
                    .fetch_optional(&pool)
                    .await
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
                    .map(Option::flatten)
            })
        }),
        reader: Arc::new(move |lang, kind, key| {
            let pool = read_pool.clone();
            Box::pin(async move {
                let entity: Option<serde_json::Value> = sqlx::query_scalar(
                    "SELECT e.data FROM world_entities e
                     JOIN world_active_version a USING(version_id)
                     JOIN world_visibility v USING(kind,key)
                     WHERE e.kind=$1 AND e.key=$2 AND e.publishable AND v.allowed",
                )
                .bind(kind)
                .bind(&key)
                .fetch_optional(&pool)
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
                Ok(entity.map(|data| world_title(&data, &key, &lang)))
            })
        }),
    };
    let app = routes(SearchState {
        pool: db.pool.clone(),
        world: Some(world),
        characters: None,
    });
    for lang in ["en", "pl"] {
        let (status, html) = get(
            app.clone(),
            &format!("/{lang}/search?kind=world&q=talizman"),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        let result = |key, title| format!("href=\"/{lang}/wiki/items/{key}\">{title}</a>");
        assert!(
            html.contains(&result("native-01", "Szafirowy Talizman")),
            "{html}"
        );
        assert_eq!(
            html.contains(&result("legacy-01", "Szafirowy Talizman")),
            lang == "pl"
        );
        for key in ["native-02", "native-03", "native-04"] {
            assert!(!html.contains(key));
        }
        let (_, html) = get(
            app.clone(),
            &format!("/{lang}/search?kind=world&q=native-01"),
        )
        .await?;
        assert!(html.contains(&result("native-01", "Szafirowy Talizman")));
        let (_, html) = get(
            app.clone(),
            &format!("/{lang}/search?kind=world&q=shadowed"),
        )
        .await?;
        assert!(!html.contains("legacy-01"));
        let (status, html) =
            get(app.clone(), &format!("/{lang}/search?kind=world&q=emblem")).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains(&result("legacy-02", "Bronze Emblem")));
    }
    let (_, html) = get(app, "/en/search?kind=world&q=ivory").await?;
    assert!(html.contains("href=\"/en/wiki/items/legacy-01\">Ivory Token</a>"));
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
        world: Some(WorldProvider {
            selection: Arc::new(|| {
                Box::pin(async { Ok(Some("00000000-0000-0000-0000-000000000000".into())) })
            }),
            reader: Arc::new(|_, _, _| Box::pin(async { Ok(None) })),
        }),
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
    // World search reads the published catalogue, so page 3 holds only the
    // 41st match and proves the replayed query and page reach the source.
    sqlx::raw_sql(
        "INSERT INTO world_versions(id,source_commit,status) VALUES ('00000000-0000-0000-0000-000000000051',repeat('a',40),'ready');
         UPDATE world_active_version SET version_id='00000000-0000-0000-0000-000000000051';
         INSERT INTO world_entities(version_id,kind,key,data,publishable)
         SELECT '00000000-0000-0000-0000-000000000051','Item','item-' || lpad(n::text,2,'0'),
                jsonb_build_object('name','żółć ogień ' || n),true
         FROM generate_series(1,41) n;
         INSERT INTO world_visibility(kind,key,allowed) SELECT kind,key,true FROM world_entities",
    )
    .execute(&db.pool)
    .await?;
    let selection_pool = db.pool.clone();
    let provider = WorldProvider {
        selection: Arc::new(move || {
            let pool = selection_pool.clone();
            Box::pin(async move {
                sqlx::query_scalar("SELECT version_id::text FROM world_active_version")
                    .fetch_optional(&pool)
                    .await
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
                    .map(Option::flatten)
            })
        }),
        reader: Arc::new(|lang, _, key| {
            Box::pin(async move { Ok(Some(format!("{lang} result {key} żółć ogień"))) })
        }),
    };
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
        assert!(body.contains(&format!("{lang} result item-41")), "{body}");
        assert!(!body.contains("item-01"), "{body}");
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
        assert!(body.contains(&format!("{other} result item-41")), "{body}");
        assert!(!body.contains("item-01"), "{body}");
    }
    db.close().await
}

#[test]
fn grouped_results_bound_each_source_and_keep_healthy_hits() {
    let mut results = Results::default();
    results.add("world", Err(StatusCode::SERVICE_UNAVAILABLE));
    assert!(!results.answered);
    for name in ["editorial", "characters"] {
        results.add(
            name,
            Ok((0..21)
                .map(|i| Hit {
                    kind: name.into(),
                    title: i.to_string(),
                    href: format!("/en/{name}/{i}"),
                })
                .collect()),
        );
    }
    assert!(results.failed && results.answered && results.more);
    assert_eq!(results.groups.len(), 2);
    for group in results.groups {
        assert_eq!(group.hits.len(), 20);
        assert_eq!(group.hits[19].title, "19");
    }
}

#[tokio::test]
async fn postgres_all_search_replays_visible_groups_and_pages() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    sqlx::raw_sql(
        "INSERT INTO news(slug,title,body,published_at) VALUES ('dragon','Dragon news','body',now());
         INSERT INTO world_versions(id,source_commit,status) VALUES ('00000000-0000-0000-0000-000000000049',repeat('a',40),'ready');
         INSERT INTO world_entities(version_id,kind,key,data,publishable)
         SELECT '00000000-0000-0000-0000-000000000049','Item','dragon-' || lpad(n::text,2,'0'),'{}',n<>1 FROM generate_series(1,24) n;
         INSERT INTO world_visibility(kind,key,allowed) SELECT kind,key,key<>'dragon-02' FROM world_entities",
    ).execute(&db.pool).await?;
    let state = SearchState {
        pool: db.pool.clone(),
        world: Some(WorldProvider {
            selection: Arc::new(|| {
                Box::pin(async { Ok(Some("00000000-0000-0000-0000-000000000049".into())) })
            }),
            reader: Arc::new(|_, _, key| {
                Box::pin(async move { Ok((key != "dragon-03").then_some(key)) })
            }),
        }),
        characters: Some(Arc::new(|lang, q, page| {
            Box::pin(async move {
                Ok(if q == "dragon" && page == 1 {
                    vec![Hit {
                        title: "Dragon".into(),
                        href: format!("/{lang}/characters/Dragon"),
                        kind: "characters".into(),
                    }]
                } else {
                    vec![]
                })
            })
        })),
    };
    let app = routes(state.clone());
    let path = "/en/search?q=dragon";
    let (first, replay) = tokio::join!(get(app.clone(), path), get(app.clone(), path));
    let (status, html) = first?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(html, replay?.1);
    assert_eq!(html.matches("/en/wiki/items/").count(), 20);
    assert!(html.contains("/en/news/dragon"));
    assert!(html.contains("/en/characters/Dragon"));
    for hidden in ["01", "02", "03", "24"] {
        assert!(!html.contains(&format!("dragon-{hidden}")));
    }
    assert!(html.contains("Next page"));
    let (status, second) = get(app.clone(), "/en/search?q=dragon&page=2").await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(second.matches("<article").count(), 1);
    assert!(second.contains("/en/wiki/items/dragon-24"));
    assert!(!second.contains("Next page"));
    let (_, editorial) = get(app.clone(), "/en/search?q=dragon&kind=editorial").await?;
    assert_eq!(editorial.matches("<article").count(), 1);
    assert!(editorial.contains("/en/news/dragon"));
    assert_eq!(
        get(app, "/en/search?q=dr%FF").await?.0,
        StatusCode::BAD_REQUEST
    );
    // Without a published world a wide search is complete, not degraded.
    let unpublished = routes(SearchState {
        world: Some(WorldProvider {
            selection: Arc::new(|| Box::pin(async { Ok(None) })),
            reader: Arc::new(|_, _, _| Box::pin(async { Ok(None) })),
        }),
        ..state.clone()
    });
    let (status, html) = get(unpublished, path).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("/en/news/dragon"));
    assert!(!html.contains("Some results are unavailable"));
    assert!(!html.contains("/en/wiki/items/"));
    let partial = routes(SearchState {
        characters: Some(Arc::new(|_, _, _| {
            Box::pin(async { Err(StatusCode::SERVICE_UNAVAILABLE) })
        })),
        ..state
    });
    let (status, html) = get(partial, path).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("Some results are unavailable"));
    assert!(html.contains("/en/news/dragon"));
    assert!(html.contains("/en/wiki/items/dragon-04"));
    assert!(!html.contains("/en/characters/"));
    db.close().await
}
