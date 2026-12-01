use super::*;
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use tower::ServiceExt;
type TestResult = Result<(), Box<dyn std::error::Error>>;

#[tokio::test]
async fn flag_off_hides_route() -> TestResult {
    let world = WorldStore::new(
        oteryn_db::lazy_pool("postgres://localhost/unreachable")?,
        WorldOptions::default(),
    );
    let app = router(Viewer {
        enabled: false,
        directory: PathBuf::from("unused"),
        world,
    });
    for path in ["/en/atlas", "/en/atlas/7/100/200", "/en/atlas?q=npc"] {
        let response = app
            .clone()
            .oneshot(Request::get(path).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    Ok(())
}

#[tokio::test]
async fn postgres_viewer_routes() -> TestResult {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("SKIPPED PostgreSQL atlas test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let admin = sqlx::PgPool::connect(&url).await?;
    let mut random = [0; 8];
    getrandom::fill(&mut random)?;
    let schema = format!(
        "atlas_test_{}",
        random
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    );
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await?;
    let search = schema.clone();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .after_connect(move |conn, _| {
            let search = search.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(search)
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    oteryn_db::migrate(&pool).await?;
    let dir = tempfile::tempdir()?;
    let app = router(Viewer {
        enabled: true,
        directory: dir.path().into(),
        world: WorldStore::new(pool.clone(), WorldOptions { enabled: true }),
    });
    let version = "a".repeat(40);
    let tile = format!("/atlas/tiles/{version}/7/0/0/0.webp");
    for path in ["/pl/atlas", "/en/atlas", tile.as_str()] {
        let response = app
            .clone()
            .oneshot(Request::get(path).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL),
            Some(&header::HeaderValue::from_static("no-store")),
            "{path}"
        );
    }
    sqlx::query("INSERT INTO world_versions(id,source_commit,status) VALUES ('01900000-0000-7000-8000-000000000001',$1,'ready')").bind(&version).execute(&pool).await?;
    sqlx::query(
        "UPDATE world_active_version SET version_id='01900000-0000-7000-8000-000000000001'",
    )
    .execute(&pool)
    .await?;
    for (kind, key, data) in [
        (
            "npc-placements",
            "visible",
            serde_json::json!({"declaration":{"npc":"public-npc","cell":{"x":100,"y":200,"floor":7}}}),
        ),
        (
            "npc-placements",
            "secret",
            serde_json::json!({"declaration":{"npc":"hidden-npc","cell":{"x":100,"y":200,"floor":7}}}),
        ),
        (
            "npc-placements",
            "prefix",
            serde_json::json!({"declaration":{"npc":"a-keeper","cell":{"x":101,"y":200,"floor":7}}}),
        ),
        (
            "npcs",
            "a-keeper",
            serde_json::json!({"definition":{"name":"Keeper of Keys"}}),
        ),
        (
            "npcs",
            "public-npc",
            serde_json::json!({"definition": {"semantics": {"presentation": {
                "state": "KNOWN", "value": {"name": {"state": "KNOWN", "value": "Keeper"}}
            }}}}),
        ),
        ("npcs", "hidden-npc", serde_json::json!({})),
    ] {
        sqlx::query("INSERT INTO world_entities(version_id,kind,key,data,publishable) VALUES ('01900000-0000-7000-8000-000000000001',$1,$2,$3,true)").bind(oteryn_world::canonical_kind(kind)).bind(key).bind(data).execute(&pool).await?;
        if key != "hidden-npc" {
            sqlx::query("INSERT INTO world_visibility(kind,key,allowed) VALUES ($1,$2,true)")
                .bind(oteryn_world::canonical_kind(kind))
                .bind(key)
                .execute(&pool)
                .await?;
        }
    }
    let target = dir.path().join(&version).join("7");
    std::fs::create_dir_all(target.join("0/0"))?;
    let bytes = b"test-tile";
    std::fs::write(target.join("0/0/0.webp"), bytes)?;
    let m = Manifest {
        format_version: 1,
        world_version: version.clone(),
        floor: 7,
        tile_size: 256,
        bounds: crate::tiles::Bounds {
            min_x: 100,
            min_y: 200,
            max_x: 356,
            max_y: 456,
        },
        levels: vec![crate::tiles::Level {
            z: 0,
            width: 256,
            height: 256,
            columns: 1,
            rows: 1,
        }],
        tiles: vec![crate::tiles::Tile {
            path: "0/0/0.webp".into(),
            sha256: format!("{:x}", Sha256::digest(bytes)),
        }],
    };
    std::fs::write(target.join("manifest.json"), serde_json::to_vec(&m)?)?;
    for wiki in [false, true] {
        let chrome = world_wiki_chrome(wiki);
        for (lang, path) in [("pl", "/pl/atlas"), ("en", "/en/atlas/7/100/200")] {
            let response = app
                .clone()
                .layer(Extension(chrome.chrome(
                    lang,
                    path,
                    oteryn_ui::Account::Anonymous,
                )))
                .oneshot(Request::get(path).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let html =
                String::from_utf8(to_bytes(response.into_body(), 1_000_000).await?.to_vec())?;
            assert!(html.contains(&format!("data-wiki-links=\"{wiki}\"")));
            assert!(html.contains("public-npc"));
            assert!(!html.contains("hidden-npc"));
        }
    }
    browser_world_wiki_links(&app, &pool).await?;

    for lang in ["pl", "en"] {
        let r = app
            .clone()
            .oneshot(
                Request::get(format!("/{lang}/atlas?x=100&y=200&z=7&zoom=0")).body(Body::empty())?,
            )
            .await?;
        assert_eq!(r.status(), StatusCode::OK);
        assert!(
            r.headers()[header::CONTENT_SECURITY_POLICY]
                .to_str()?
                .contains("nonce-")
        );
        let body = String::from_utf8(to_bytes(r.into_body(), 1_000_000).await?.to_vec())?;
        assert!(body.contains(&format!("lang=\"{lang}\"")));
        assert!(body.contains("&#34;x&#34;:100"));
        assert!(body.contains("aria-describedby=\"help status\""));
        assert!(body.contains("id=\"status\" role=\"status\" aria-atomic=\"true\""));
        assert!(body.contains(&translate(lang, "controls")));
        assert!(body.contains(&translate(lang, "position")));
        assert!(body.contains("public-npc"));
        assert!(!body.contains("hidden-npc"));
    }
    let mut bodies = Vec::new();
    for path in [
        "/en/atlas/7/100/200?zoom=0",
        "/en/atlas?x=100&y=200&z=7&zoom=0",
    ] {
        let response = app
            .clone()
            .oneshot(Request::get(path).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let body = String::from_utf8(to_bytes(response.into_body(), 1_000_000).await?.to_vec())?;
        let data = body.split_once("data-map=\"").ok_or("map data")?.1;
        bodies.push(data.split_once('"').ok_or("map data end")?.0.to_owned());
    }
    assert_eq!(bodies[0], bodies[1]);
    let response = app
        .clone()
        .oneshot(Request::get("/en/atlas?q=KEEPER").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body = String::from_utf8(to_bytes(response.into_body(), 1_000_000).await?.to_vec())?;
    let exact = body
        .find(">Keeper (100, 200, 7)</a>")
        .ok_or("exact match")?;
    let prefix = body
        .find(">Keeper of Keys (101, 200, 7)</a>")
        .ok_or("prefix match")?;
    assert!(exact < prefix);
    assert!(!body.contains("hidden-npc"));
    let pinned_tile = format!("{tile}?publication=01900000-0000-7000-8000-000000000001");
    assert_eq!(
        app.clone()
            .oneshot(Request::get(&pinned_tile).body(Body::empty())?)
            .await?
            .status(),
        StatusCode::OK
    );
    let next = uuid::Uuid::now_v7();
    sqlx::query("INSERT INTO world_versions(id,source_commit,status) VALUES ($1,$2,'ready')")
        .bind(next)
        .bind(&version)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE world_active_version SET version_id=$1")
        .bind(next)
        .execute(&pool)
        .await?;
    assert_eq!(
        app.clone()
            .oneshot(Request::get(&pinned_tile).body(Body::empty())?)
            .await?
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    sqlx::query(
        "UPDATE world_active_version SET version_id='01900000-0000-7000-8000-000000000001'",
    )
    .execute(&pool)
    .await?;
    let mut publisher = pool.begin().await?;
    sqlx::query("LOCK TABLE world_entities IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *publisher)
        .await?;
    let page = tokio::spawn(
        app.clone()
            .oneshot(Request::get("/en/atlas").body(Body::empty())?),
    );
    // Wait until the viewer has read its initial publication and reaches the marker read.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_locks
                 WHERE relation='world_entities'::regclass AND mode='AccessShareLock' AND NOT granted)",
            ).fetch_one(&pool).await?;
            if waiting {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    }).await??;
    sqlx::query("UPDATE world_active_version SET version_id=$1")
        .bind(next)
        .execute(&mut *publisher)
        .await?;
    publisher.commit().await?;
    assert_eq!(page.await??.status(), StatusCode::SERVICE_UNAVAILABLE);
    sqlx::query(
        "UPDATE world_active_version SET version_id='01900000-0000-7000-8000-000000000001'",
    )
    .execute(&pool)
    .await?;
    for path in [
        "/en/atlas/7/100/200?x=100",
        "/en/atlas/7/99/200",
        "/en/atlas?q=%00",
        "/en/atlas?x=-1&y=200",
        "/en/atlas?x=99&y=200",
        "/en/atlas?x=100",
        "/en/atlas?x=100&x=101&y=200",
        "/en/atlas?zoom=999",
        "/en/atlas?unknown=1",
    ] {
        assert_eq!(
            app.clone()
                .oneshot(Request::get(path).body(Body::empty())?)
                .await?
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(
        app.clone()
            .oneshot(Request::get(&tile).body(Body::empty())?)
            .await?
            .status(),
        StatusCode::OK
    );
    std::fs::remove_file(target.join("0/0/0.webp"))?;
    assert_eq!(
        app.clone()
            .oneshot(Request::get(tile).body(Body::empty())?)
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        app.clone()
            .oneshot(Request::get("/en/atlas?z=99").body(Body::empty())?)
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    let pinned = app
        .oneshot(
            Request::get("/en/atlas?z=99&version=01900000-0000-7000-8000-000000000001")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(pinned.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(pinned.headers()[header::CACHE_CONTROL], "no-store");
    let pinned_body = String::from_utf8(to_bytes(pinned.into_body(), 4096).await?.to_vec())?;
    assert!(pinned_body.contains("World data is currently unavailable."));
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    admin.close().await;
    Ok(())
}

fn world_wiki_chrome(wiki: bool) -> oteryn_ui::Registry {
    use oteryn_ui::{Group, Registry};
    let mut registry = Registry::default();
    registry.section(
        wiki,
        "creatures",
        "thais-home-bestiary",
        "wiki/creatures",
        Group::World,
        false,
    );
    registry
}

async fn browser_world_wiki_links(app: &Router, pool: &sqlx::PgPool) -> TestResult {
    let Ok(node) = std::env::var("PORTAL_ATLAS_BROWSER_NODE") else {
        return Ok(());
    };
    for (kind, key, data) in [
        ("Creature", "creature:viewer-rat", serde_json::json!({})),
        (
            "Spawn.Source",
            "viewer-spawn",
            serde_json::json!({"declaration": {"points": [
                {"cell":{"x":110,"y":210,"floor":7},"creature":"creature:viewer-rat","respawn_ms":60000}
            ]}}),
        ),
    ] {
        sqlx::query("INSERT INTO world_entities(version_id,kind,key,data,publishable) SELECT version_id,$1,$2,$3,true FROM world_active_version")
            .bind(kind).bind(key).bind(data).execute(pool).await?;
        sqlx::query("INSERT INTO world_visibility(kind,key,allowed) VALUES ($1,$2,true)")
            .bind(kind)
            .bind(key)
            .execute(pool)
            .await?;
    }
    let mut servers = Vec::new();
    let mut origins = Vec::new();
    for wiki in [false, true] {
        let bound = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        origins.push(format!("http://{}", bound.local_addr()?));
        let app = app
            .clone()
            .merge(crate::spawns::router(pool.clone(), true, true))
            .nest_service(
                "/static",
                tower_http::services::ServeDir::new(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../../static"
                )),
            )
            .layer(axum::middleware::from_fn(crate::spawns::viewer_policy))
            .layer(axum::middleware::from_fn_with_state(
                oteryn_web::chrome::Shell {
                    registry: world_wiki_chrome(wiki),
                    sessions: oteryn_web::session::SessionLayer::new(pool.clone()),
                },
                oteryn_web::chrome::middleware,
            ));
        servers.push(tokio::spawn(async move { axum::serve(bound, app).await }));
    }
    let output = tokio::task::spawn_blocking(move || {
        std::process::Command::new(node)
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/src/world_wiki_links_browser.cjs"
            ))
            .args(origins)
            .output()
    })
    .await;
    for server in servers {
        server.abort();
    }
    let output = output??;
    assert!(
        output.status.success(),
        "wiki links browser test failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}
