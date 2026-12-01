use super::*;
use oteryn_world::catalog::{Candidate, CatalogStore, Fence, Source};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

const CREATURE: &str = "oteryn:creature.rat";
const NPC: &str = "oteryn:npc.guide";
const COMMIT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

#[derive(Clone, Copy)]
enum Surface {
    Npcs,
    Spawns,
    Delivery,
}

impl Surface {
    fn kind(self) -> &'static str {
        match self {
            Self::Npcs => "npcs",
            Self::Spawns | Self::Delivery => "creatures",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::Npcs => NPC,
            Self::Spawns | Self::Delivery => CREATURE,
        }
    }

    async fn assert_links(self, app: &Router, expected: StatusCode) {
        let linked = expected == StatusCode::OK;
        for lang in ["pl", "en"] {
            let target = format!("/{lang}/wiki/{}/{}", self.kind(), segment(self.key()));
            let paths = match self {
                Self::Npcs => vec![
                    format!("/{lang}/atlas?x=100&y=200&z=7&q=Guide"),
                    format!("/{lang}/atlas/7/100/200"),
                ],
                Self::Spawns => vec![format!(
                    "/atlas/spawns?version={COMMIT}&floor=7&min_x=100&min_y=200&max_x=100&max_y=200"
                )],
                Self::Delivery => vec![format!("/{lang}/atlas/delivery?item=item%3Aore")],
            };
            for path in paths {
                let (status, body) = get(app, &path).await;
                assert_eq!(status, StatusCode::OK, "{path}");
                assert!(body.contains(self.key()), "{path} lost the Atlas label");
                match self {
                    Self::Npcs => {
                        let keys = if linked {
                            format!("[&#34;{NPC}&#34;]")
                        } else {
                            "[]".to_owned()
                        };
                        assert!(
                            body.contains(&format!("&#34;wiki_npcs&#34;:{keys}")),
                            "{path}"
                        );
                        if path.contains("q=Guide") {
                            assert!(body.contains("Guide (100, 200, 7)</a>"));
                        }
                        // This viewer is mounted without the spawn overlay.
                        assert_eq!(
                            get(app, &format!("/atlas/spawns-text/{lang}")).await.0,
                            StatusCode::NOT_FOUND
                        );
                    }
                    Self::Spawns => {
                        let points: serde_json::Value = serde_json::from_str(&body).unwrap();
                        assert_eq!(points[0]["creature"], CREATURE);
                        assert_eq!(points[0]["wiki_link"], linked);
                        assert_eq!(points[0]["cell"], json!({"x":100,"y":200,"floor":7}));
                    }
                    Self::Delivery => {
                        let label = if linked {
                            format!("<a href=\"{target}\">{CREATURE}</a>")
                        } else {
                            CREATURE.to_owned()
                        };
                        assert!(body.contains(&format!("<h2>{label}</h2>")));
                    }
                }
            }
            assert_eq!(get(app, &target).await.0, expected, "{target}");
        }
    }
}

async fn get(app: &Router, path: &str) -> (StatusCode, String) {
    let response = app
        .clone()
        .oneshot(
            Request::get(path)
                .extension(ConnectInfo(
                    "127.0.0.1:12345".parse::<std::net::SocketAddr>().unwrap(),
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 1_000_000).await.unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

async fn publish(db: &Database, npc: &str, creature: &str) -> (Source, Candidate) {
    let mut value = catalog_fixture::supported_source();
    value["capability_manifest"] = json!(
        ["creature", "item", "npc"]
            .map(|capability_id| { json!({"capability_id":capability_id,"support":"supported"}) })
    );
    value["completeness_manifest"] = json!(
        ["creature", "item", "npc"]
            .map(|capability_id| { json!({"capability_id":capability_id,"state":"complete"}) })
    );
    let item = value["entities"][0].take();
    value["entities"] = json!([
        {"type":"creature","content_key":creature,"capability_id":"creature","data":{"name":"Rat"}},
        item,
        {"type":"npc","content_key":npc,"capability_id":"npc","data":{"name":"Guide"}}
    ]);
    let fixture = catalog_fixture::emit(value);
    let source = Source::local(
        "test-only.json".into(),
        Fence {
            source_revision: fixture.text("source_revision"),
            authority_epoch: fixture.text("authority_epoch"),
            ruleset_id: fixture.text("ruleset_id"),
            content_profile_id: fixture.text("content_profile_id"),
            snapshot_id: fixture.text("snapshot_id"),
        },
        fixture.sha256(),
    );
    let candidate =
        oteryn_world::catalog::verify(&fixture.bytes, &fixture.sidecar, &source.fence).unwrap();
    candidate.persist_inactive(&db.pool).await.unwrap();
    candidate.publish(&db.pool).await.unwrap();
    (source, candidate)
}

async fn check_surface(surface: Surface) {
    let Some(db) = Database::open().await else {
        return;
    };
    for (kind, key, data) in [
        ("npcs", NPC, json!({"name":"Guide"})),
        (
            "creatures",
            CREATURE,
            json!({"name":"Rat","loot":"loot:rat"}),
        ),
        ("items", "item:ore", json!({"name":"Ore"})),
        (
            "loot",
            "loot:rat",
            json!({"algorithm":"IndependentBernoulliPpm","entries":[
                {"item":"item:ore","probability_ppm":125000,"min_count":1,"max_count":1}
            ]}),
        ),
    ] {
        db.entity(kind, key, data, true, true).await;
    }
    sqlx::query("INSERT INTO world_entities(version_id,kind,key,data,publishable)
                 VALUES($1,'Spawn.Source','spawn',$2,true),($1,'npc-placements','placement',$3,true)")
        .bind(db.version)
        .bind(json!({"declaration":{"points":[{"creature":CREATURE,"respawn_ms":1000,"cell":{"x":100,"y":200,"floor":7}}]}}))
        .bind(json!({"declaration":{"npc":NPC,"cell":{"x":100,"y":200,"floor":7}}}))
        .execute(&db.pool)
        .await
        .unwrap();
    db.world().allow("Spawn.Source", "spawn").await.unwrap();
    db.world()
        .allow("npc-placements", "placement")
        .await
        .unwrap();

    let directory: PathBuf = std::env::temp_dir().join(format!("atlas_links_{}", db.version));
    let floor = directory.join(COMMIT).join("7");
    std::fs::create_dir_all(&floor).unwrap();
    std::fs::write(
        floor.join("manifest.json"),
        serde_json::to_vec(&json!({
            "format_version":1,"world_version":COMMIT,"floor":7,"tile_size":256,
            "bounds":{"min_x":100,"min_y":200,"max_x":356,"max_y":456},
            "levels":[{"z":0,"width":256,"height":256,"columns":1,"rows":1}],"tiles":[]
        }))
        .unwrap(),
    )
    .unwrap();
    let atlas = oteryn_atlas::web::router(oteryn_atlas::web::Viewer {
        enabled: true,
        directory: directory.clone(),
        world: db.world(),
    })
    .merge(oteryn_atlas::spawns::router(
        db.pool.clone(),
        matches!(surface, Surface::Spawns),
        true,
    ))
    .merge(oteryn_atlas::delivery::router(
        db.pool.clone(),
        oteryn_atlas::delivery::Options { enabled: true },
        WorldOptions { enabled: true },
    ));
    let build_app = |enabled, catalog| {
        let mut state = EntityState::new(db.pool.clone(), enabled);
        state.catalog = catalog;
        let links = state.atlas_links();
        let app = mount(Router::new(), state).merge(atlas.clone());
        match links {
            Some(links) => app.layer(axum::Extension(links)),
            None => app,
        }
    };

    let (_, retained) = publish(&db, NPC, CREATURE).await;
    let (source, current) = publish(&db, "oteryn:npc.other", "oteryn:creature.other").await;
    let ready = Arc::new(AtomicBool::new(false));
    let catalog =
        CatalogStore::new(db.pool.clone(), Some(source.clone())).with_readiness(ready.clone());
    surface
        .assert_links(
            &build_app(false, Some(catalog.clone())),
            StatusCode::NOT_FOUND,
        )
        .await;
    surface
        .assert_links(&build_app(true, None), StatusCode::OK)
        .await;
    let app = build_app(true, Some(catalog));
    surface
        .assert_links(&app, StatusCode::SERVICE_UNAVAILABLE)
        .await;

    ready.store(true, Ordering::Release);
    surface.assert_links(&app, StatusCode::NOT_FOUND).await;
    // Seed the durable result of an operator rollback. The configured source pin
    // stays put while the retained version becomes the Wiki destination.
    sqlx::query(
        "UPDATE world_catalog_publication SET configured_snapshot_id=snapshot_id,
                 snapshot_id=$1,rollback_selected=true WHERE singleton",
    )
    .bind(retained.snapshot_id())
    .execute(&db.pool)
    .await
    .unwrap();
    surface.assert_links(&app, StatusCode::OK).await;
    current.publish(&db.pool).await.unwrap();
    assert!(retained.publish(&db.pool).await.is_err());
    surface.assert_links(&app, StatusCode::OK).await;

    let ready = Arc::new(AtomicBool::new(false));
    let app = build_app(
        true,
        Some(CatalogStore::new(db.pool.clone(), Some(source)).with_readiness(ready.clone())),
    );
    surface
        .assert_links(&app, StatusCode::SERVICE_UNAVAILABLE)
        .await;
    ready.store(true, Ordering::Release);
    surface.assert_links(&app, StatusCode::OK).await;
    std::fs::remove_dir_all(directory).unwrap();
    db.close().await;
}

#[tokio::test]
async fn postgres_atlas_npc_links_follow_wiki_without_spawn_overlay() {
    check_surface(Surface::Npcs).await;
}

#[tokio::test]
async fn postgres_atlas_spawn_links_follow_wiki_catalogue() {
    check_surface(Surface::Spawns).await;
}

#[tokio::test]
async fn postgres_atlas_delivery_links_follow_wiki_catalogue() {
    check_surface(Surface::Delivery).await;
}
