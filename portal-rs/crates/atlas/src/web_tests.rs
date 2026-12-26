use super::*;
use crate::tiles::PublishedMarker;
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use tower::ServiceExt;
type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn map_labels_prefer_local_names_and_fall_back_to_valid_text() {
    let mut creature = Entity {
        kind: "Creature".into(),
        version_id: Uuid::nil(),
        key: "stone-golem".into(),
        data: serde_json::json!({
            "definition":{"names":{"pl":"Kamienny golem", "en":"bad\nname"}, "name":"Stone golem"}
        }),
    };
    assert_eq!(entity_name(&creature, "pl"), "Kamienny golem");
    assert_eq!(entity_name(&creature, "en"), "Stone golem");
    creature.data = serde_json::json!({"name":"  "});
    assert_eq!(entity_name(&creature, "pl"), "stone-golem");
}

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

struct PublishedWikiNpc;

impl WikiLinks for PublishedWikiNpc {
    fn visible_keys<'a>(
        &'a self,
        _lang: &'a str,
        _version: Uuid,
        kind: &'a str,
        keys: &'a [&'a str],
    ) -> Pin<Box<dyn Future<Output = HashSet<String>> + Send + 'a>> {
        Box::pin(async move {
            assert_eq!(kind, "npcs");
            keys.iter()
                .filter(|key| **key == "catalog-npc")
                .map(|key| (*key).to_owned())
                .collect()
        })
    }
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
            sha256: hex::encode(Sha256::digest(bytes)),
        }],
    };
    let manifest = FloorManifest {
        tiles: m,
        published_markers: vec![
            released_marker("public-npc", 108, None),
            released_marker("catalog-npc", 110, None),
            released_marker("hidden-npc", 109, None),
            released_marker("public-npc", 112, Some("vetoed")),
            released_marker("public-npc", 113, None),
            released_marker("public-npc", 114, Some("historical-veto")),
        ],
    };
    for (key, x, publishable) in [("vetoed", 112, true), ("source-private", 113, false)] {
        let data = serde_json::json!({"declaration":{"npc":"public-npc","cell":{"x":x,"y":200,"floor":7}}});
        sqlx::query("INSERT INTO world_entities(version_id,kind,key,data,publishable) VALUES ('01900000-0000-7000-8000-000000000001','npc-placements',$1,$2,$3)")
            .bind(key).bind(data).bind(publishable).execute(&pool).await?;
    }
    let world = WorldStore::new(pool.clone(), WorldOptions { enabled: true });
    world.allow("npc-placements", "vetoed").await?;
    world.deny("npc-placements", "historical-veto").await?;
    std::fs::write(target.join("manifest.json"), serde_json::to_vec(&manifest)?)?;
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
        assert!(body.contains("&#34;wiki_entities&#34;:false"));
        assert!(body.contains("&#34;x&#34;:100"));
        assert!(body.contains("aria-describedby=\"help status\""));
        assert!(body.contains("id=\"status\" role=\"status\" aria-atomic=\"true\""));
        assert!(body.contains(&translate(lang, "controls")));
        assert!(body.contains(&translate(lang, "position")));
        assert!(body.contains("public-npc"));
        assert!(body.contains("&#34;public-npc&#34;:&#34;Keeper&#34;"));
        let publication = "01900000-0000-7000-8000-000000000001";
        assert!(body.contains(&format!("/{lang}/atlas?z=7&amp;version={publication}")));
        assert!(body.contains(&format!(
            "/{lang}/atlas/7/100/200?version={publication}\">Keeper (100, 200, 7)</a>"
        )));
        assert!(body.contains(&translate(lang, "fullscreen")));
        assert!(body.contains("&#34;entity_key&#34;:&#34;public-npc&#34;,&#34;x&#34;:108"));
        assert!(!body.contains("&#34;x&#34;:109"));
        assert!(!body.contains("hidden-npc"));
        assert!(body.contains("&#34;x&#34;:112"));
    }
    world.deny("npc-placements", "vetoed").await?;
    for path in ["/en/atlas?q=keeper", "/en/atlas/7/100/200?q=keeper"] {
        let response = app
            .clone()
            .oneshot(Request::get(path).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let body = String::from_utf8(to_bytes(response.into_body(), 1_000_000).await?.to_vec())?;
        assert!(body.contains("&#34;x&#34;:108"));
        for x in [112, 113, 114] {
            assert!(!body.contains(&format!("&#34;x&#34;:{x}")), "{path}");
            assert!(!body.contains(&format!("/7/{x}/200")), "{path}");
        }
        assert!(!body.contains("placement_key"));
    }
    let wiki: Arc<dyn WikiLinks> = Arc::new(PublishedWikiNpc);
    let response = app
        .clone()
        .layer(Extension(wiki))
        .oneshot(Request::get("/en/atlas?q=catalog-npc").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body = String::from_utf8(to_bytes(response.into_body(), 1_000_000).await?.to_vec())?;
    assert!(body.contains("&#34;entity_key&#34;:&#34;catalog-npc&#34;,&#34;x&#34;:110"));
    assert!(!body.contains("hidden-npc"));
    let wiki_enabled = app.clone().layer(Extension(WikiEntityLinks(true)));
    for path in ["/en/atlas", "/pl/atlas/7/100/200"] {
        let response = wiki_enabled
            .clone()
            .oneshot(Request::get(path).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let body = String::from_utf8(to_bytes(response.into_body(), 1_000_000).await?.to_vec())?;
        assert!(body.contains("&#34;wiki_entities&#34;:true"));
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
    let publication = "01900000-0000-7000-8000-000000000001";
    let localized = app.clone().layer(axum::middleware::from_fn_with_state(
        oteryn_web::chrome::Shell {
            registry: oteryn_ui::Registry::default(),
            sessions: oteryn_web::session::SessionLayer::new(pool.clone()),
        },
        oteryn_web::chrome::middleware,
    ));
    for (lang, other) in [("en", "pl"), ("pl", "en")] {
        for (route, prefix) in [("/atlas", "x=100&y=200&z=7&"), ("/atlas/7/100/200", "")] {
            let suffix = format!("?{prefix}zoom=0&version={publication}&q=Keeper");
            let path = format!("/{lang}{route}{suffix}");
            let response = localized
                .clone()
                .oneshot(Request::get(&path).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let body =
                String::from_utf8(to_bytes(response.into_body(), 1_000_000).await?.to_vec())?;
            let link = format!("/{other}{route}{suffix}");
            let escaped = link.replace('&', "&#38;");
            assert!(body.contains(&format!("hreflang=\"{other}\" href=\"{escaped}\"")));
            assert!(body.contains(&format!("href=\"{escaped}\" lang=\"{other}\"")));
            let response = localized
                .clone()
                .oneshot(Request::get(&link).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let body =
                String::from_utf8(to_bytes(response.into_body(), 1_000_000).await?.to_vec())?;
            assert!(body.contains("&#34;x&#34;:100"));
            assert!(body.contains(">Keeper (100, 200, 7)</a>"));
        }
    }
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
        .clone()
        .oneshot(
            Request::get("/en/atlas?z=99&version=01900000-0000-7000-8000-000000000001")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(pinned.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(pinned.headers()[header::CACHE_CONTROL], "no-store");
    let pinned_body = String::from_utf8(to_bytes(pinned.into_body(), 4096).await?.to_vec())?;
    assert!(pinned_body.contains("World data is currently unavailable."));

    let stale = app
        .oneshot(Request::get(format!("/en/atlas?version={next}")).body(Body::empty())?)
        .await?;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    assert_eq!(stale.headers()[header::CACHE_CONTROL], "no-store");
    let stale_body = String::from_utf8(to_bytes(stale.into_body(), 4096).await?.to_vec())?;
    assert!(
        stale_body.contains("This Atlas link is for a world publication that is no longer active.")
    );
    pool.close().await;
    oteryn_db::test_support::drop_fixture_schema(&admin, &schema).await?;
    admin.close().await;
    Ok(())
}

fn released_marker(npc: &str, x: u32, key: Option<&str>) -> PublishedMarker {
    PublishedMarker {
        marker: NpcMarker {
            entity_key: npc.into(),
            x,
            y: 200,
            floor: 7,
        },
        placement_key: key.map(str::to_owned),
    }
}

#[test]
fn atlas_release_vetoes_keyed_and_legacy_markers_before_search() -> TestResult {
    // This is the old flattened v1 format, plus the optional placement key.
    let manifest: FloorManifest = serde_json::from_value(serde_json::json!({
        "format_version": 1, "world_version": "a".repeat(40), "floor": 7, "tile_size": 256,
        "bounds": {"min_x": 100, "min_y": 200, "max_x": 356, "max_y": 456},
        "levels": [{"z": 0, "width": 256, "height": 256, "columns": 1, "rows": 1}],
        "tiles": [],
        "published_markers": [
            {"entity_key": "public-npc", "x": 112, "y": 200, "floor": 7, "placement_key": "denied"},
            {"entity_key": "public-npc", "x": 113, "y": 200, "floor": 7},
            {"entity_key": "public-npc", "x": 115, "y": 200, "floor": 7, "placement_key": "approved"}
        ]
    }))?;
    let snapshot = NpcMarkerSnapshot {
        version_id: Uuid::nil(),
        public_entities: vec![],
        placement_vetoes: vec![
            ("denied".into(), None),
            (
                "legacy-denied".into(),
                Some(serde_json::json!({
                    "declaration": {"npc": "public-npc", "cell": {"x": 113, "y": 200, "floor": 7}}
                })),
            ),
        ],
    };
    let markers = marker_candidates(&[manifest], &snapshot, &HashMap::new());
    assert_eq!(markers, [released_marker("public-npc", 115, None).marker]);
    let hits = rank_markers("public-npc", "en", &markers, &HashMap::new());
    assert_eq!(hits.iter().map(|hit| hit.x).collect::<Vec<_>>(), [115]);
    Ok(())
}

#[tokio::test]
async fn atlas_release_preflight_requires_matching_complete_artifacts() -> TestResult {
    const VERSION: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const OTHER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const LEGACY: &str = include_str!(
        "../../../test-support/staging-atlas/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/7/manifest.json"
    );
    const TILE: &[u8] = include_bytes!(
        "../../../test-support/staging-atlas/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/7/0/0/0.webp"
    );
    let dir = tempfile::tempdir()?;
    let floor = dir.path().join(VERSION).join("7");
    let path = floor.join("0/0/0.webp");
    std::fs::create_dir_all(floor.join("0/0"))?;
    std::fs::write(floor.join("manifest.json"), LEGACY)?;
    assert!(!release_available(dir.path(), VERSION).await);
    std::fs::write(&path, TILE)?;
    assert!(release_available(dir.path(), VERSION).await);
    assert!(!release_available(dir.path(), OTHER).await);
    std::fs::write(&path, b"corrupt")?;
    assert!(!release_available(dir.path(), VERSION).await);
    std::fs::write(&path, TILE)?;
    let mut manifest: Manifest = serde_json::from_str(LEGACY)?;
    manifest.tiles.clear();
    std::fs::write(floor.join("manifest.json"), serde_json::to_vec(&manifest)?)?;
    assert!(!release_available(dir.path(), VERSION).await);
    Ok(())
}
