#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use serde_json::json;
enum WikiCreatures {
    Disabled,
    Legacy,
    Catalog(std::sync::Arc<oteryn_world::catalog::CatalogStore>),
}

enum WikiFixture {
    Legacy(WorldStore),
    Catalog(std::sync::Arc<oteryn_world::catalog::CatalogStore>),
}

impl crate::web::WikiLinks for WikiFixture {
    fn visible_keys<'a>(
        &'a self,
        _lang: &'a str,
        publication: Uuid,
        kind: &'a str,
        keys: &'a [&'a str],
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = std::collections::HashSet<String>> + Send + 'a>,
    > {
        Box::pin(async move {
            assert_eq!(kind, "creatures");
            let entities = match self {
                Self::Legacy(store) => store.get_entities("Creature", keys).await.unwrap(),
                Self::Catalog(catalog) => catalog.get_entities("Creature", keys).await.unwrap(),
            };
            entities
                .into_iter()
                .filter(|entity| entity.version_id == publication)
                .map(|entity| entity.key)
                .collect()
        })
    }
}

fn delivery_with_wiki(
    pool: sqlx::PgPool,
    options: Options,
    world: oteryn_world::WorldOptions,
    static_dir: std::path::PathBuf,
    atlas_directory: Option<std::path::PathBuf>,
    wiki: WikiCreatures,
) -> axum::Router {
    let app = http::with_static(pool.clone(), options, world, static_dir, atlas_directory);
    let fixture = match wiki {
        WikiCreatures::Disabled => return app,
        WikiCreatures::Legacy => WikiFixture::Legacy(WorldStore::new(pool, world)),
        WikiCreatures::Catalog(catalog) => WikiFixture::Catalog(catalog),
    };
    let resolver: std::sync::Arc<dyn crate::web::WikiLinks> = std::sync::Arc::new(fixture);
    app.layer(axum::Extension(resolver))
}

pub(super) fn snapshot() -> Snapshot {
    let version = Uuid::now_v7();
    let records = vec![
        ("Item", "item:ore", json!({})),
        ("Item", "item:currency", json!({})),
        ("NPC", "npc:broker", json!({})),
        (
            shops::KIND,
            "shop:public",
            json!({"direction":"npc_sell_offer","npc":"npc:broker","item":"item:ore","currency":"item:currency","unit_price":27,"item_subtype":-1}),
        ),
        (
            shops::KIND,
            "shop:hidden",
            json!({"direction":"npc_sell_offer","npc":"npc:hidden","item":"item:ore","currency":"item:currency","unit_price":919191,"item_subtype":-1}),
        ),
        (
            "Creature",
            "creature:rat",
            json!({"loot":{"key":"loot:rat"},"level":5}),
        ),
        (
            "Loot",
            "loot:rat",
            json!({"algorithm":"IndependentBernoulliPpm","entries":[{"item":{"key":"item:ore"},"probability_ppm":125000,"min_count":2,"max_count":2}]}),
        ),
        (
            "Spawn.Source",
            "spawn:one",
            json!({"city":"Town","points":[{"cell":{"x":10,"y":20,"floor":7},"creature":"creature:rat","respawn_ms":60000}]}),
        ),
        (
            "Quest",
            "quest:ore",
            json!({"stages":[{"key":"s1","kind":"collect","item":{"key":"item:ore"},"count":10},{"key":"s2","kind":"item","item_resolution":"ambiguous","objective":"ore"}]}),
        ),
    ];
    Snapshot::from_visible(
        version,
        records
            .into_iter()
            .map(|(kind, key, data)| Entity {
                version_id: version,
                kind: kind.into(),
                key: key.into(),
                data,
            })
            .collect(),
    )
    .unwrap()
}
fn filters() -> Filters {
    Filters {
        item: Some("item:ore".into()),
        count: Some(10),
        ..Filters::default()
    }
}
#[test]
fn discovery_joins_and_filters() {
    let s = snapshot();
    let d = s.discover(Options { enabled: true }, &filters()).unwrap();
    assert_eq!(d.sources.len(), 1);
    let src = &d.sources[0];
    assert_eq!(src.tier, Some(1));
    assert_eq!(src.spawns[0].floor, 7);
    assert_eq!(
        serde_json::to_value(&src.spawns).unwrap()[0]["respawn_ms"],
        60000
    );
    assert_eq!(src.estimate.as_ref().unwrap().expected_kills, 40.0);
    assert!(d.requirements[1].item.is_none());
    for f in [
        Filters {
            floor: Some(8),
            ..filters()
        },
        Filters {
            level: Some(4),
            ..filters()
        },
        Filters {
            city: Some("Other".into()),
            ..filters()
        },
        Filters {
            rarity: Some(1),
            ..filters()
        },
        Filters {
            q: Some("other".into()),
            ..filters()
        },
    ] {
        assert!(
            s.discover(Options { enabled: true }, &f)
                .unwrap()
                .sources
                .is_empty()
        );
    }
}
#[test]
fn discovery_keeps_spawn_locations_without_respawn_timers() {
    let mut s = snapshot();
    let spawn = s
        .entities
        .get_mut(&("Spawn.Source".into(), "spawn:one".into()))
        .unwrap();
    spawn["points"] = json!([
        {"cell":{"x":10,"y":20,"floor":7},"creature":"creature:rat","respawn_ms":null},
        {"cell":{"x":11,"y":20,"floor":7},"creature":"creature:rat"},
        {"cell":{"x":12,"y":20,"floor":7},"creature":"creature:rat","respawn_ms":0},
        {"cell":{"x":13,"y":20,"floor":7},"creature":"creature:rat","respawn_ms":"60000"},
        {"cell":{"x":-1,"y":20,"floor":7},"creature":"creature:rat","respawn_ms":null},
        {"cell":{"x":14,"y":20,"floor":8},"creature":"creature:rat","respawn_ms":60000}
    ]);
    let delivery = s
        .discover(
            Options { enabled: true },
            &Filters {
                floor: Some(7),
                city: Some("Town".into()),
                ..filters()
            },
        )
        .unwrap();
    assert_eq!(delivery.sources.len(), 1);
    assert_eq!(
        serde_json::to_value(&delivery.sources[0].spawns).unwrap(),
        json!([
            {"x":10,"y":20,"floor":7,"respawn_ms":null,"city":"Town"},
            {"x":11,"y":20,"floor":7,"respawn_ms":null,"city":"Town"}
        ])
    );
}
#[test]
fn refusal_and_bad_input() {
    let s = snapshot();
    assert_eq!(
        s.discover(Options::default(), &filters()).unwrap_err(),
        Error::Disabled
    );
    assert_eq!(
        s.discover(
            Options { enabled: true },
            &Filters {
                count: Some(0),
                ..filters()
            }
        )
        .unwrap_err(),
        Error::InvalidInput
    );
    assert_eq!(
        s.discover(
            Options { enabled: true },
            &Filters {
                item: Some("hidden".into()),
                ..filters()
            }
        )
        .unwrap_err(),
        Error::Unavailable
    );
    assert!(wiki_map_link("xx", "items", "ore").is_err());
    assert_eq!(
        wiki_map_link("en", "items", "oteryn:item.ore").unwrap(),
        "/en/atlas/delivery?item=oteryn%3Aitem.ore"
    );
    assert!(
        Snapshot::from_visible(
            s.version,
            vec![Entity {
                version_id: Uuid::now_v7(),
                kind: "Item".into(),
                key: "x".into(),
                data: json!({})
            }]
        )
        .is_err()
    );
}
#[test]
fn uncertain_quantities_and_missing_relations_deny() {
    let mut s = snapshot();
    s.entities
        .get_mut(&("Loot".into(), "loot:rat".into()))
        .unwrap()["entries"][0]["max_count"] = json!(3);
    assert!(
        s.discover(Options { enabled: true }, &filters())
            .unwrap()
            .sources[0]
            .estimate
            .is_none()
    );
    s.entities.remove(&("Loot".into(), "loot:rat".into()));
    assert!(
        s.discover(Options { enabled: true }, &filters())
            .unwrap()
            .sources
            .is_empty()
    );
}
// SOURCE: Oteryn/Oteryn-Atlas tests/farm-intelligence.mjs, revision 0bbd188.
// Independent convolution oracle and numeric regression vectors ported to Rust.
fn oracle(required: usize, p: f64, c: f64) -> u64 {
    let mut d = vec![1.0];
    for k in 1..=1000 {
        let mut next = vec![0.0; d.len() + 1];
        for (i, m) in d.iter().enumerate() {
            next[i] += m * (1.0 - p);
            next[i + 1] += m * p;
        }
        d = next;
        if d.iter().skip(required).sum::<f64>() + 1e-12 >= c {
            return k;
        }
    }
    panic!("oracle envelope exceeded")
}
#[test]
fn bernoulli_independent_oracle() {
    for (required, ppm) in [(5, 125000), (1, 500000), (3, 750000)] {
        let e = estimate::fixed(required * 2, 2, ppm).unwrap();
        for (actual, c) in [(e.p50_kills, 0.5), (e.p80_kills, 0.8), (e.p95_kills, 0.95)] {
            assert_eq!(
                actual,
                oracle(required as usize, f64::from(ppm) / 1_000_000.0, c)
            );
        }
    }
}
#[test]
fn numeric_extremes_and_envelopes() {
    use estimate::*;
    assert_eq!(fixed(1, 1, 0), Err(EstimateError::Unreachable));
    let e = fixed(7, 3, 1_000_000).unwrap();
    assert_eq!(
        (e.expected_kills, e.p50_kills, e.p80_kills, e.p95_kills),
        (3.0, 3, 3, 3)
    );
    let e = fixed(1, 1, 100).unwrap();
    assert_eq!(
        e.p95_kills,
        ((1.0_f64 - 0.95).ln() / (-0.0001_f64).ln_1p()).ceil() as u64
    );
    let e = fixed(10_000, 1, 999_999).unwrap();
    assert!((e.expected_kills - 10_000.0 / 0.999999).abs() < 1e-9);
    assert_eq!(
        (e.p50_kills, e.p80_kills, e.p95_kills),
        (10_000, 10_000, 10_000)
    );
    for (t, q, p) in [(0, 1, 1), (100001, 1, 1), (100000, 1, 1), (1, 1, 1000001)] {
        assert!(fixed(t, q, p).is_err());
    }
    let e = exact_pmf(
        3,
        &[
            Outcome {
                quantity: 0,
                probability_ppm: 500000,
            },
            Outcome {
                quantity: 2,
                probability_ppm: 500000,
            },
        ],
    )
    .unwrap();
    assert_eq!(
        (e.expected_kills, e.p50_kills, e.p80_kills, e.p95_kills),
        (4.0, 3, 5, 8)
    );
    assert_eq!(
        exact_pmf(
            4,
            &[Outcome {
                quantity: 0,
                probability_ppm: 1_000_000
            }]
        ),
        Err(EstimateError::Unreachable)
    );
    assert!(
        exact_pmf(
            1,
            &[Outcome {
                quantity: 1,
                probability_ppm: 1
            }]
        )
        .is_err()
    );
    assert!(exact_pmf(5001, &[]).is_err());
    assert!(
        exact_pmf(
            1,
            &[Outcome {
                quantity: 1,
                probability_ppm: 500000
            }; 2]
        )
        .is_err()
    );
}
#[tokio::test]
async fn http_disabled_and_bad_filters() {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://localhost/test")
        .unwrap();
    for (delivery, world, path, status) in [
        (false, true, "/en/atlas/delivery", 404),
        (true, false, "/en/atlas/delivery?unknown=1", 404),
        (true, true, "/pl/atlas/delivery?count=no", 400),
        (true, true, "/en/atlas/delivery?unknown=1", 400),
    ] {
        let response = router(
            pool.clone(),
            Options { enabled: delivery },
            oteryn_world::WorldOptions { enabled: world },
        )
        .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
        assert_eq!(response.status().as_u16(), status);
        assert_eq!(response.headers()["cache-control"], "no-store");
        let body = String::from_utf8(
            axum::body::to_bytes(response.into_body(), 8192)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        if status == 404 {
            assert!(body.contains("/static/css/components.css"));
            assert!(!body.contains("/atlas/delivery.css"));
            assert!(body.contains("Unavailable"));
        } else {
            assert!(body.contains("/atlas/delivery.css"));
            assert!(body.contains(if path.starts_with("/pl") {
                "Nieprawidłowe filtry"
            } else {
                "Invalid filters"
            }));
        }
    }
}

async fn database() -> Option<(sqlx::PgPool, String)> {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("Skipping delivery PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
        return None;
    };
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .unwrap();
    let schema = format!("delivery_{}", Uuid::now_v7().simple());
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE SCHEMA {schema}; SET search_path TO {schema}"
    )))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::raw_sql(include_str!(
        "../../../../migrations/20261105151225_t14_world_store.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    let s = snapshot();
    sqlx::query("INSERT INTO world_versions(id,source_commit,status) VALUES ($1,$2,'ready')")
        .bind(s.version)
        .bind("a".repeat(40))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE world_active_version SET version_id=$1")
        .bind(s.version)
        .execute(&pool)
        .await
        .unwrap();
    for ((kind, key), data) in s.entities {
        // Match actual Game record envelopes, with synthetic content only.
        let data = if kind == "Spawn.Source" {
            json!({"declaration":data})
        } else {
            json!({"definition":data})
        };
        sqlx::query("INSERT INTO world_entities VALUES ($1,$2,$3,$4,true)")
            .bind(s.version)
            .bind(&kind)
            .bind(&key)
            .bind(data)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO world_visibility(kind,key,allowed) VALUES ($1,$2,true)")
            .bind(kind)
            .bind(key)
            .execute(&pool)
            .await
            .unwrap();
    }
    Some((pool, schema))
}
async fn cleanup(pool: sqlx::PgPool, schema: String) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
}

#[tokio::test]
async fn postgres_http_delivery_renders_rare_drop_percentiles() {
    use axum::{body::Body, body::to_bytes, http::Request};
    use tower::ServiceExt;

    let Some((pool, schema)) = database().await else {
        return;
    };
    sqlx::query("UPDATE world_entities SET data = $1 WHERE kind = 'Loot' AND key = 'loot:rat'")
        .bind(
            json!({"definition":{"algorithm":"IndependentBernoulliPpm","entries":[
                {"item":{"key":"item:ore"},"probability_ppm":1,"min_count":1,"max_count":1}
            ]}}),
        )
        .execute(&pool)
        .await
        .unwrap();
    let response = router(
        pool.clone(),
        Options { enabled: true },
        oteryn_world::WorldOptions { enabled: true },
    )
    .oneshot(
        Request::get("/en/atlas/delivery?item=item%3Aore&count=770")
            .body(Body::empty())
            .unwrap(),
    )
    .await
    .unwrap();
    let linked = delivery_with_wiki(
        pool.clone(),
        Options { enabled: true },
        oteryn_world::WorldOptions { enabled: true },
        "static".into(),
        None,
        WikiCreatures::Legacy,
    )
    .oneshot(
        Request::get("/en/atlas/delivery?item=item%3Aore&count=770")
            .body(Body::empty())
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(linked.status(), 200);
    let linked = to_bytes(linked.into_body(), 1_000_000).await.unwrap();
    let linked = std::str::from_utf8(&linked).unwrap();
    let version = WorldStore::new(pool.clone(), oteryn_world::WorldOptions { enabled: true })
        .active_version_id()
        .await
        .unwrap()
        .unwrap();
    assert!(linked.contains(&format!(
        r#"<h2><a href="/en/wiki/creatures/creature%3Arat?version={version}">creature:rat</a>"#
    )));
    cleanup(pool, schema).await;

    assert_eq!(response.status(), 200);
    let body = to_bytes(response.into_body(), 1_000_000).await.unwrap();
    let body = std::str::from_utf8(&body).unwrap();
    assert!(body.contains("<h2>creature:rat</h2>"));
    assert!(!body.contains("href=\"/en/wiki/creatures/"));
    let label = "Estimated kills (expected, P50, P80, P95)";
    let estimate = body
        .split_once(label)
        .unwrap()
        .1
        .split("</p>")
        .next()
        .unwrap();
    // Independently computed by inverting the regularized incomplete beta at 60 digits.
    assert_eq!(
        estimate,
        ": 770000000.00; P50: 769666692; P80: 793251520; P95: 816204217"
    );
}

#[tokio::test]
async fn postgres_http_delivery_omits_revoked_legacy_wiki_link() {
    use axum::{body::Body, body::to_bytes, http::Request};
    use oteryn_world::WorldOptions;
    use sqlx::postgres::PgPoolOptions;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tower::ServiceExt;

    let Some((pool, schema)) = database().await else {
        return;
    };
    let world = WorldOptions { enabled: true };
    let store = WorldStore::new(pool.clone(), world);
    let version = store.active_version_id().await.unwrap().unwrap();
    sqlx::query(
        "INSERT INTO world_entities(version_id, kind, key, data, publishable)
         SELECT version_id, kind, 'creature:mouse', data, publishable FROM world_entities
         WHERE version_id=$1 AND kind='Creature' AND key='creature:rat'",
    )
    .bind(version)
    .execute(&pool)
    .await
    .unwrap();
    store.allow("Creature", "creature:mouse").await.unwrap();

    let make_app = |pool, enabled, wiki| {
        delivery_with_wiki(
            pool,
            Options { enabled },
            world,
            "static".into(),
            None,
            wiki,
        )
    };
    let request = async |app: axum::Router, uri: String| {
        let response = app
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status().as_u16();
        let bytes = to_bytes(response.into_body(), 1_000_000).await.unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    };
    let mut raced_pages = Vec::new();
    for lang in ["en", "pl"] {
        let uri = format!("/{lang}/atlas/delivery?item=item%3Aore&version={version}");
        let rat_href = format!(r#"href="/{lang}/wiki/creatures/creature%3Arat?version={version}""#);
        let legacy = make_app(pool.clone(), true, WikiCreatures::Legacy);
        store.allow("Creature", "creature:rat").await.unwrap();
        let (status, visible) = request(legacy.clone(), uri.clone()).await;
        assert_eq!(status, 200);
        assert!(visible.contains(&rat_href));

        let (status, wiki_off) = request(
            make_app(pool.clone(), true, WikiCreatures::Disabled),
            uri.clone(),
        )
        .await;
        assert_eq!(status, 200);
        assert!(wiki_off.contains("<h2>creature:rat</h2>"));
        assert!(!wiki_off.contains("/wiki/creatures/"));

        let (status, delivery_off) = request(
            make_app(pool.clone(), false, WikiCreatures::Legacy),
            uri.clone(),
        )
        .await;
        assert_eq!(status, 404);
        assert!(!delivery_off.contains("/wiki/creatures/"));
        let (status, invalid) = request(legacy.clone(), format!("{uri}&count=0")).await;
        assert_eq!(status, 400);
        assert!(!invalid.contains("/wiki/creatures/"));

        // Commit the denial on a different connection after the request's snapshot
        // query returns, before the reader connection can run its next query.
        let writer = store.clone();
        let first_release = AtomicBool::new(true);
        let reader = PgPoolOptions::new()
            .max_connections(1)
            .after_release(move |_, _| {
                let writer = writer.clone();
                let first = first_release.swap(false, Ordering::Relaxed);
                Box::pin(async move {
                    if first {
                        writer
                            .deny("Creature", "creature:rat")
                            .await
                            .map_err(|err| sqlx::Error::Protocol(err.to_string()))?;
                    }
                    Ok(true)
                })
            })
            .connect_lazy_with(
                (*pool.connect_options())
                    .clone()
                    .options([("search_path", schema.as_str())]),
            );
        let (status, raced) = request(
            make_app(reader.clone(), true, WikiCreatures::Legacy),
            uri.clone(),
        )
        .await;
        reader.close().await;
        assert_eq!(status, 200);
        assert_eq!(store.active_version_id().await.unwrap(), Some(version));
        // Legacy Wiki detail uses this public lookup and returns 404 for None.
        assert!(
            store
                .get_entity("Creature", "creature:rat")
                .await
                .unwrap()
                .is_none()
        );
        let (status, retried) = request(legacy, uri).await;
        assert_eq!(status, 200);
        assert!(!retried.contains("creature:rat"));
        raced_pages.push((lang, rat_href, raced));
    }
    cleanup(pool, schema).await;
    for (lang, rat_href, html) in raced_pages {
        assert!(
            !html.contains(&rat_href),
            "{lang}: linked to the revoked creature"
        );
        assert!(html.contains("<h2>creature:rat</h2>"));
        assert!(html.contains(&format!(
            r#"href="/{lang}/wiki/creatures/creature%3Amouse?version={version}""#
        )));
    }
}

#[tokio::test]
async fn postgres_http_delivery_keeps_unroutable_creature_as_text() {
    use axum::{body::Body, body::to_bytes, http::Request};
    use tower::ServiceExt;

    let Some((pool, schema)) = database().await else {
        return;
    };
    sqlx::query("UPDATE world_entities SET key='..' WHERE kind='Creature' AND key='creature:rat'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE world_visibility SET key='..' WHERE kind='Creature' AND key='creature:rat'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let app = delivery_with_wiki(
        pool.clone(),
        Options { enabled: true },
        oteryn_world::WorldOptions { enabled: true },
        "static".into(),
        None,
        WikiCreatures::Legacy,
    );
    for lang in ["pl", "en"] {
        let response = app
            .clone()
            .oneshot(
                Request::get(format!("/{lang}/atlas/delivery?item=item%3Aore"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let body = to_bytes(response.into_body(), 1_000_000).await.unwrap();
        let body = std::str::from_utf8(&body).unwrap();
        assert!(body.contains("<h2>..</h2>"));
        assert!(!body.contains("/wiki/creatures/.."));
    }
    cleanup(pool, schema).await;
}

#[tokio::test]

async fn postgres_http_delivery_links_only_selected_wiki_creatures() {
    check_catalog_delivery_links(true).await;
}

#[tokio::test]
async fn postgres_http_delivery_refuses_links_to_another_wiki_publication() {
    check_catalog_delivery_links(false).await;
}

async fn check_catalog_delivery_links(check_matching: bool) {
    use axum::{body::Body, body::to_bytes, http::Request};
    use oteryn_world::catalog::{CatalogStore, Fence, Source};
    use tower::ServiceExt;

    let Some((pool, schema)) = database().await else {
        return;
    };
    for migration in [
        include_str!("../../../../migrations/20261105220207_t14c_world_names.sql"),
        include_str!("../../../../migrations/20261107120001_world_catalog_candidates.up.sql"),
        include_str!("../../../../migrations/20261107120003_world_catalog_publication.up.sql"),
        include_str!(
            "../../../../migrations/20261115120014_fix_a2-13-world-atlas-wiki_authority.sql"
        ),
        include_str!(
            "../../../../migrations/20261128134700_gap_contract_12_world_catalog_rollback_selection.sql"
        ),
    ] {
        sqlx::raw_sql(migration).execute(&pool).await.unwrap();
    }
    let version = Uuid::now_v7();
    let fence = Fence {
        snapshot_id: format!("sha256:{}", "b".repeat(64)),
        source_revision: "c".repeat(40),
        authority_epoch: "test-epoch".into(),
        ruleset_id: "test-ruleset".into(),
        content_profile_id: "test-profile".into(),
    };
    let digest = "d".repeat(64);
    sqlx::query("INSERT INTO world_versions(id,source_commit,status) VALUES ($1,$2,'ready')")
        .bind(version)
        .bind(&fence.source_revision)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO world_catalog_candidates(
            snapshot_id, artifact_sha256, source_revision, authority_epoch,
            ruleset_id, content_profile_id, artifact
         ) VALUES ($1,$2,$3,$4,$5,$6,$7)",
    )
    .bind(&fence.snapshot_id)
    .bind(&digest)
    .bind(&fence.source_revision)
    .bind(&fence.authority_epoch)
    .bind(&fence.ruleset_id)
    .bind(&fence.content_profile_id)
    .bind(b"synthetic projection fixture".as_slice())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO world_catalog_versions VALUES ($1,$2,ARRAY['creature'])")
        .bind(&fence.snapshot_id)
        .bind(version)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE world_catalog_publication SET snapshot_id=$1")
        .bind(&fence.snapshot_id)
        .execute(&pool)
        .await
        .unwrap();

    let catalog = CatalogStore::new(
        pool.clone(),
        Some(Source::local("unused.json".into(), fence, digest)),
    );
    let app = delivery_with_wiki(
        pool.clone(),
        Options { enabled: true },
        oteryn_world::WorldOptions { enabled: true },
        "static".into(),
        None,
        WikiCreatures::Catalog(std::sync::Arc::new(catalog.clone())),
    );
    for publishable in [None, Some(false), Some(true)] {
        if let Some(publishable) = publishable {
            sqlx::query(
                "INSERT INTO world_entities(version_id, kind, key, data, publishable)
                 VALUES ($1,'Creature','creature:rat','{}',$2)
                 ON CONFLICT (version_id, kind, key) DO UPDATE SET publishable=EXCLUDED.publishable",
            )
            .bind(version)
            .bind(publishable)
            .execute(&pool)
            .await
            .unwrap();
        }
        let expected_link = publishable == Some(true);
        assert_eq!(
            catalog
                .get_entity("Creature", "creature:rat")
                .await
                .unwrap()
                .is_some(),
            expected_link,
        );
        let response = app
            .clone()
            .oneshot(
                Request::get("/en/atlas/delivery?item=item%3Aore")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let body = to_bytes(response.into_body(), 1_000_000).await.unwrap();
        let html = std::str::from_utf8(&body).unwrap();
        assert!(html.contains("creature:rat</"));
        assert!(!html.contains(r#"href="/en/wiki/creatures/creature%3Arat"#));
    }
    if check_matching {
        // Use the same ready publication for both readers.
        sqlx::query(
            "INSERT INTO world_entities(version_id,kind,key,data,publishable)
             SELECT $1,e.kind,e.key,e.data,e.publishable
             FROM world_entities e JOIN world_active_version p ON p.version_id=e.version_id
             WHERE p.singleton
             ON CONFLICT (version_id,kind,key) DO UPDATE SET data=EXCLUDED.data,
                 publishable=EXCLUDED.publishable",
        )
        .bind(version)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("UPDATE world_active_version SET version_id=$1 WHERE singleton")
            .bind(version)
            .execute(&pool)
            .await
            .unwrap();
        let response = app
            .oneshot(
                Request::get("/en/atlas/delivery?item=item%3Aore")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let body = to_bytes(response.into_body(), 1_000_000).await.unwrap();
        let html = std::str::from_utf8(&body).unwrap();
        assert!(html.contains(&format!(
            r#"href="/en/wiki/creatures/creature%3Arat?version={version}""#
        )));
    }
    cleanup(pool, schema).await;
}

#[tokio::test]
async fn postgres_http_delivery_map_link_reaches_viewer() {
    let started = std::time::Instant::now();
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;
    let Some((pool, schema)) = database().await else {
        return;
    };
    let version = WorldStore::new(pool.clone(), oteryn_world::WorldOptions { enabled: true })
        .active_version_id()
        .await
        .unwrap()
        .unwrap();
    let unavailable = [
        (11, 21, 8, StatusCode::SERVICE_UNAVAILABLE),
        (256, 20, 7, StatusCode::BAD_REQUEST),
        (10, 256, 7, StatusCode::BAD_REQUEST),
    ];
    let points = unavailable.map(|(x, y, floor, _)| {
        json!({
            "cell": {"x":x,"y":y,"floor":floor},
            "creature": "creature:rat",
            "respawn_ms": 60000
        })
    });
    sqlx::query(
        "UPDATE world_entities
         SET data=jsonb_set(data, '{declaration,points}', (data #> '{declaration,points}') || $1)
         WHERE version_id=$2 AND kind='Spawn.Source' AND key='spawn:one'",
    )
    .bind(json!(points))
    .bind(version)
    .execute(&pool)
    .await
    .unwrap();
    let without_viewer = router(
        pool.clone(),
        Options { enabled: true },
        oteryn_world::WorldOptions { enabled: true },
    );
    let response = without_viewer
        .oneshot(
            Request::get("/en/atlas/delivery?item=item%3Aore")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let html = to_bytes(response.into_body(), 1_000_000).await.unwrap();
    let html = std::str::from_utf8(&html).unwrap();
    assert!(html.contains("<li>(10, 20, 7)</li>"));
    assert!(!html.contains(r#"href="/en/atlas?"#));

    let directory = tempfile::tempdir().unwrap();
    let commit = "a".repeat(40);
    let target = directory.path().join(&commit).join("7");
    std::fs::create_dir_all(target.join("0/0")).unwrap();
    let tile = target.join("0/0/0.webp");
    std::fs::write(&tile, b"RIFF-delivery-tile").unwrap();
    let manifest = crate::tiles::Manifest {
        format_version: 1,
        world_version: commit,
        floor: 7,
        tile_size: 256,
        bounds: crate::tiles::Bounds {
            min_x: 0,
            min_y: 0,
            max_x: 256,
            max_y: 256,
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
            sha256: hex::encode(<sha2::Sha256 as sha2::Digest>::digest(
                std::fs::read(&tile).unwrap(),
            )),
        }],
    };
    std::fs::write(
        target.join("manifest.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    // Use the same route registrations merged by production dispatch.
    let app = delivery_with_wiki(
        pool.clone(),
        Options { enabled: true },
        oteryn_world::WorldOptions { enabled: true },
        "static".into(),
        Some(directory.path().into()),
        WikiCreatures::Disabled,
    )
    .merge(crate::web::router(crate::web::Viewer {
        enabled: true,
        directory: directory.path().into(),
        world: WorldStore::new(pool.clone(), oteryn_world::WorldOptions { enabled: true }),
    }));
    for lang in ["en", "pl"] {
        let response=app.clone().oneshot(Request::builder().uri(format!("/{lang}/atlas/delivery?item=item%3Aore&count=10&level=&floor=&city=&rarity=&q=&creature=")).body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(response.status(), 200);
        let body = String::from_utf8(
            to_bytes(response.into_body(), 1_000_000)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        if let Ok(dir) = std::env::var("PORTAL_DELIVERY_PREVIEW_DIR") {
            let dir = std::path::Path::new(&dir);
            std::fs::create_dir_all(dir.join("atlas")).unwrap();
            std::fs::write(dir.join(format!("{lang}.html")), &body).unwrap();
            let response = router(
                pool.clone(),
                Options { enabled: true },
                oteryn_world::WorldOptions { enabled: true },
            )
            .oneshot(
                Request::builder()
                    .uri("/atlas/delivery.css")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
            std::fs::write(
                dir.join("atlas/delivery.css"),
                to_bytes(response.into_body(), 100_000).await.unwrap(),
            )
            .unwrap();
        }
        assert!(body.contains("40.00"));
        assert!(body.contains("npc:broker"));
        assert!(body.contains("27 item:currency"));
        assert!(!body.contains("npc:hidden"));
        assert!(!body.contains("919191"));
        let stale = app
            .clone()
            .oneshot(
                Request::get(format!("/{lang}/atlas/delivery?version={}", Uuid::now_v7()))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stale.status(), 404);
        let link = body
            .split("href=\"")
            .skip(1)
            .map(|part| part.split('"').next().unwrap())
            .find(|link| {
                link.starts_with(&format!("/{lang}/atlas?"))
                    || link.starts_with(&format!("/{lang}/atlas/"))
            })
            .unwrap()
            .replace("&amp;", "&");
        let response = app
            .clone()
            .oneshot(Request::get(&link).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(
            link,
            format!("/{lang}/atlas?x=10&y=20&z=7&version={version}")
        );
        let viewer = String::from_utf8(
            to_bytes(response.into_body(), 1_000_000)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        for coordinate in ["&#34;x&#34;:10", "&#34;y&#34;:20", "&#34;floor&#34;:7"] {
            assert!(viewer.contains(coordinate), "missing {coordinate}");
        }
        for (x, y, floor, status) in unavailable {
            let response = app
                .clone()
                .oneshot(
                    Request::get(format!(
                        "/{lang}/atlas?x={x}&y={y}&z={floor}&version={version}"
                    ))
                    .body(Body::empty())
                    .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), status);
            assert!(
                body.contains(&format!("<li>({x}, {y}, {floor})</li>")),
                "unavailable coordinate ({x}, {y}, {floor}) must be plain text"
            );
        }
        assert_eq!(body.matches(&format!("href=\"/{lang}/atlas?")).count(), 1);
        assert!(body.contains("P95:"));
        assert!(body.contains(&format!("lang=\"{lang}\"")));
    }
    // A tile that no longer matches its manifest digest must not be linked.
    std::fs::write(&tile, b"tampered").unwrap();
    let response = app
        .clone()
        .oneshot(
            Request::get("/en/atlas/delivery?item=item%3Aore&count=10")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = String::from_utf8(
        to_bytes(response.into_body(), 1_000_000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(body.contains("<li>(10, 20, 7)</li>"));
    assert!(!body.contains("href=\"/en/atlas?"));
    assert!(!body.contains("class=\"delivery-map\""));
    cleanup(pool, schema).await;
    eprintln!(
        "postgres_http_delivery_map_link_reaches_viewer duration: {:?}",
        started.elapsed()
    );
}
#[tokio::test]
async fn postgres_delivery_overlay_uses_ranked_sources_and_matching_tiles() {
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use sha2::{Digest, Sha256};
    use tower::ServiceExt;

    let Some((pool, schema)) = database().await else {
        return;
    };
    let directory = tempfile::tempdir().unwrap();
    let commit = "a".repeat(40);
    let world = oteryn_world::WorldOptions { enabled: true };
    let store = WorldStore::new(pool.clone(), world);
    let version = store.active_version_id().await.unwrap().unwrap();
    let add = |kind, key, data| {
        sqlx::query("INSERT INTO world_entities VALUES ($1,$2,$3,$4,true)")
            .bind(version)
            .bind(kind)
            .bind(key)
            .bind(data)
    };
    for (kind, key, data) in [
        (
            "Creature",
            "creature:weaker",
            json!({"loot":"loot:rat","level":10}),
        ),
        ("Creature", "creature:unrelated", json!({"level":1})),
        (
            "Spawn.Source",
            "spawn:lower",
            json!({"city":"Town","points":[
                {"cell":{"x":30,"y":40,"floor":8},"creature":"creature:weaker","respawn_ms":null},
                {"cell":{"x":50,"y":60,"floor":8},"creature":"creature:unrelated","respawn_ms":60000}
            ]}),
        ),
    ] {
        add(kind, key, data).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO world_visibility(kind,key,allowed) VALUES ($1,$2,true)")
            .bind(kind)
            .bind(key)
            .execute(&pool)
            .await
            .unwrap();
    }

    let write_manifest = |floor: u8, world_version: &str| {
        let path = directory.path().join(&commit).join(floor.to_string());
        let tile = path.join("0/0/0.webp");
        std::fs::create_dir_all(path.join("0/0")).unwrap();
        image::RgbaImage::from_pixel(256, 256, image::Rgba([12, 30, 20, 255]))
            .save(&tile)
            .unwrap();
        let manifest = crate::tiles::Manifest {
            format_version: 1,
            world_version: world_version.into(),
            floor,
            tile_size: 256,
            bounds: crate::tiles::Bounds {
                min_x: 0,
                min_y: 0,
                max_x: 256,
                max_y: 256,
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
                sha256: hex::encode(Sha256::digest(std::fs::read(tile).unwrap())),
            }],
        };
        std::fs::write(
            path.join("manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
    };
    for floor in [7u8, 8] {
        write_manifest(floor, &commit);
    }

    let app = delivery_with_wiki(
        pool.clone(),
        Options { enabled: true },
        world,
        "static".into(),
        Some(directory.path().into()),
        WikiCreatures::Legacy,
    )
    .merge(crate::web::router(crate::web::Viewer {
        enabled: true,
        directory: directory.path().into(),
        world: store.clone(),
    }));
    let get_delivery = |query: &str| {
        let query = query.to_owned();
        let app = app.clone();
        async move {
            let response = app
                .oneshot(
                    Request::get(format!("/en/atlas/delivery?{query}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            String::from_utf8(
                to_bytes(response.into_body(), 1_000_000)
                    .await
                    .unwrap()
                    .to_vec(),
            )
            .unwrap()
        }
    };
    let body = get_delivery("item=item%3Aore").await;
    let filtered = get_delivery("item=item%3Aore&floor=8").await;

    let tab_page = get_delivery(
        "tab=all&item=item%3Aore&count=10&creature=Rat%20%26%20Co&q=a%2Bb&floor=8&city=%C5%81%C3%B3d%C5%BA&level=9&rarity=3",
    ).await;
    let hrefs: Vec<_> = tab_page
        .split("href=\"?tab=")
        .skip(1)
        .take(3)
        .filter_map(|link| link.split('"').next())
        .collect();
    assert_eq!(hrefs.len(), 3);
    for (href, tab) in hrefs.into_iter().zip(["all", "creatures", "quests"]) {
        assert!(href.starts_with(&format!("{tab}&amp;version=")));
        for field in [
            "item=item%3Aore",
            "count=10",
            "creature=Rat%20%26%20Co",
            "q=a%2Bb",
            "floor=8",
            "city=%C5%81%C3%B3d%C5%BA",
            "level=9",
            "rarity=3",
        ] {
            assert!(
                href.split("&amp;").any(|part| part == field),
                "{field} missing from {href}"
            );
        }
        let target = get_delivery(&format!("tab={}", href.replace("&amp;", "&"))).await;
        assert!(target.contains("name=\"count\" type=\"number\" value=\"10\""));
    }
    let unselected = get_delivery("").await;
    let mut tiles = Vec::new();
    for floor in [7, 8] {
        let url = format!("/atlas/tiles/{commit}/{floor}/0/0/0.webp");
        let tile = app
            .clone()
            .oneshot(Request::get(&url).body(Body::empty()).unwrap())
            .await
            .unwrap();
        tiles.push((url, tile.status()));
    }

    write_manifest(8, &"b".repeat(40));
    let mismatched = get_delivery("item=item%3Aore").await;
    write_manifest(8, &commit);

    let selected = load(&store)
        .await
        .unwrap()
        .discover(Options { enabled: true }, &filters())
        .unwrap();
    let next = Uuid::now_v7();
    sqlx::query("INSERT INTO world_versions(id,source_commit,status) VALUES ($1,$2,'ready')")
        .bind(next)
        .bind(&commit)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE world_active_version SET version_id=$1")
        .bind(next)
        .execute(&pool)
        .await
        .unwrap();
    let stale = overlay::render(&store, directory.path(), &selected, "Map", "Floor").await;
    cleanup(pool, schema).await;

    assert_eq!(body.matches("class=\"delivery-map\"").count(), 2);
    assert!(body.contains("<circle cx=\"10\" cy=\"20\""));
    assert!(body.contains("<circle cx=\"30\" cy=\"40\""));
    assert!(!body.contains("<circle cx=\"50\" cy=\"60\""));
    assert!(body.find(">creature:rat</a>").unwrap() < body.find(">creature:weaker</a>").unwrap());
    for (url, status) in tiles {
        assert!(body.contains(&format!("{url}?publication={version}")));
        assert_eq!(status, 200);
    }
    assert_eq!(filtered.matches("class=\"delivery-map\"").count(), 1);
    assert!(filtered.contains("<circle cx=\"30\" cy=\"40\""));
    assert!(filtered.contains(&format!(
        "/en/atlas?x=30&amp;y=40&amp;z=8&amp;version={version}"
    )));
    assert!(!filtered.contains("<circle cx=\"10\" cy=\"20\""));
    assert!(!unselected.contains("class=\"delivery-map\""));
    assert!(!mismatched.contains("class=\"delivery-map\""));
    assert!(mismatched.contains("The item source map is unavailable."));
    assert!(stale.is_none());
    assert!(mismatched.contains(">creature:rat</a>"));
    assert!(mismatched.contains(">creature:weaker</a>"));
}

#[tokio::test]
async fn postgres_denied_loot_and_currency_are_excluded() {
    let Some((pool, schema)) = database().await else {
        return;
    };
    sqlx::query(
        "UPDATE world_visibility SET allowed=false WHERE kind='Loot' OR key='item:currency'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let store = WorldStore::new(pool.clone(), oteryn_world::WorldOptions { enabled: true });
    let s = load(&store).await.unwrap();
    let delivery = s.discover(Options { enabled: true }, &filters()).unwrap();
    assert!(delivery.sources.is_empty());
    assert!(delivery.shops.is_empty());
    cleanup(pool, schema).await;
}
#[tokio::test]
async fn postgres_bad_item_and_disabled_world() {
    let Some((pool, schema)) = database().await else {
        return;
    };
    let store = WorldStore::new(pool.clone(), oteryn_world::WorldOptions { enabled: true });
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    for (lang, notice) in [
        ("en", "This item is unavailable."),
        ("pl", "Ten przedmiot jest niedostępny."),
    ] {
        let response = super::http::router(
            pool.clone(),
            Options { enabled: true },
            oteryn_world::WorldOptions { enabled: true },
        )
        .oneshot(
            Request::get(format!("/{lang}/atlas/delivery?item=missing"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        assert!(std::str::from_utf8(&body).unwrap().contains(notice));
    }
    for (path, wrong_world, expected) in [
        ("/en/atlas/delivery", false, StatusCode::OK),
        ("/en/atlas/delivery", true, StatusCode::NOT_FOUND),
        ("/atlas/delivery.css", false, StatusCode::OK),
        ("/atlas/delivery.css", true, StatusCode::NOT_FOUND),
    ] {
        let response = http::router(
            pool.clone(),
            Options { enabled: true },
            oteryn_world::WorldOptions {
                enabled: !wrong_world,
            },
        )
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
        assert_eq!(response.status(), expected, "{path}");
    }
    let s = load(&store).await.unwrap();
    assert_eq!(
        s.discover(
            Options { enabled: true },
            &Filters {
                item: Some("missing".into()),
                ..filters()
            }
        )
        .unwrap_err(),
        Error::Unavailable
    );
    assert_eq!(
        load(&WorldStore::new(
            pool.clone(),
            oteryn_world::WorldOptions::default()
        ))
        .await
        .unwrap_err(),
        Error::Unavailable
    );
    cleanup(pool, schema).await;
}

#[test]
fn recipe_targets_preserve_resolution_without_name_matching() {
    let mut s = snapshot();
    s.entities.insert(("Quest".into(),"quest:ore".into()),json!({"oteryn_recipe":{"payload":{"recipe":{"stages":[{"kind":"collect","key":"s1","count":2,"target_items":[{"item":{"key":"item:ore"}},{"name":"ore","item_resolution":"ambiguous"},{"item":{"key":"item:ore"},"item_resolution":"unresolved"}]}]}}}}));
    let r = s.requirements();
    assert_eq!(r.len(), 3);
    assert_eq!(r[0].item.as_deref(), Some("item:ore"));
    assert!(r[1].item.is_none());
    assert!(r[2].item.is_none());
    assert!(s.creature_items("creature:rat").contains("item:ore"));
    assert!(s.creature_items("unknown").is_empty());
}
#[test]
fn original_rational_extremes() {
    let e = estimate::fixed_rational(1, 1, 7, 2_000_000_000).unwrap();
    assert_eq!(
        e.p95_kills,
        ((1.0_f64 - 0.95).ln() / (-(7.0_f64 / 2_000_000_000.0)).ln_1p()).ceil() as u64
    );
    assert_eq!(
        estimate::fixed_rational(1, 1, 1, 3).unwrap().expected_kills,
        3.0
    );
    assert!(estimate::fixed_rational(1, 1, 1, 0).is_err());
}

#[test]
fn maximum_count_many_sources_has_bounded_estimate_work() {
    let mut s = snapshot();
    let one = s
        .discover(
            Options { enabled: true },
            &Filters {
                count: Some(100_000),
                ..filters()
            },
        )
        .unwrap();
    assert!(one.sources[0].estimate.is_none());
    for i in 0..1000 {
        s.entities.insert(
            ("Creature".into(), format!("source-{i}")),
            json!({"loot":"loot:rat", "level":1}),
        );
    }
    let d = s
        .discover(
            Options { enabled: true },
            &Filters {
                count: Some(100_000),
                ..filters()
            },
        )
        .unwrap();
    assert_eq!(d.sources.len(), 1001);
    assert!(d.sources.iter().all(|source| source.estimate.is_none()));
    // Identical estimates reuse a request-local result rather than exhausting the budget.
    let d = s
        .discover(
            Options { enabled: true },
            &Filters {
                count: Some(4000),
                ..filters()
            },
        )
        .unwrap();
    assert!(d.sources.iter().all(|source| source.estimate.is_some()));
}

#[test]
fn catalog_item_keys_have_bounded_typed_syntax() {
    for value in ["rope", "item:ore", "oteryn:item.quest_ore", "123"] {
        assert!(
            Filters {
                item: Some(value.into()),
                ..Filters::default()
            }
            .validate()
            .is_ok()
        );
    }
    for value in [
        "item:",
        "oteryn:item.ore/other",
        "oteryn::item",
        "ore name",
        "item:?ore",
        "oteryn:creature.rat",
        "oteryn:item..",
        "oteryn:item.Upper",
    ] {
        assert_eq!(
            Filters {
                item: Some(value.into()),
                ..Filters::default()
            }
            .validate(),
            Err(Error::InvalidInput)
        );
    }
}

#[test]
fn each_quest_target_uses_its_own_count() {
    let mut s = snapshot();
    s.entities.insert(
        ("Quest".into(), "quest:ore".into()),
        json!({
            "stages":[{"kind":"collect","key":"ore","count":20,
                "target_items":[{"item":"item:ore","count":5}],
                "reward_items":[{"item":"item:currency","count":2},{"name":"ore"}]}]
        }),
    );
    let entries = s.requirements();
    assert_eq!(entries[0].count, Some(5));
    assert!(!entries[0].reward);
    assert!(entries[1].reward);
    assert_eq!(entries[1].item.as_deref(), Some("item:currency"));
    assert_eq!(entries[1].count, Some(2));
    assert!(entries[2].item.is_none());
}

#[test]
fn approved_shop_offers_preserve_unit_terms_and_require_visible_endpoints() {
    let mut s = snapshot();
    let result = s.discover(Options { enabled: true }, &filters()).unwrap();
    assert_eq!(result.shops.len(), 1);
    let shop = &result.shops[0];
    assert!(matches!(shop.direction, shops::Direction::NpcSellOffer));
    assert_eq!(
        (
            &*shop.npc,
            &*shop.currency,
            shop.unit_price,
            shop.item_subtype
        ),
        ("npc:broker", "item:currency", 27, -1)
    );
    let offer = s
        .entities
        .get_mut(&(shops::KIND.into(), "shop:public".into()))
        .unwrap();
    offer["unit_price"] = json!(0);
    assert!(
        s.discover(Options { enabled: true }, &filters())
            .unwrap()
            .shops
            .is_empty()
    );
}

#[test]
fn bernoulli_percentile_distinguishes_equality_from_a_near_miss() {
    // For three kills and two required drops the tail is 3p² − 2p³.
    assert_eq!(estimate::fixed(2, 1, 500_000).unwrap().p50_kills, 3);
    assert_eq!(
        estimate::fixed_rational(2, 1, 4_000_000_000_000_000, 8_000_000_000_000_001)
            .unwrap()
            .p50_kills,
        4
    );
    assert_eq!(
        estimate::fixed_rational(1, 1, 7_599_999_999_999_999, 7_999_999_999_999_999)
            .unwrap()
            .p95_kills,
        2
    );
}

#[tokio::test]
async fn postgres_delivery_locale_switch_keeps_selected_result_and_publication() {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    let (pool, schema) = database().await.expect("PostgreSQL required");
    let version: Uuid = sqlx::query_scalar("SELECT version_id FROM world_active_version")
        .fetch_one(&pool)
        .await
        .unwrap();
    let app = router(
        pool.clone(),
        Options { enabled: true },
        oteryn_world::WorldOptions { enabled: true },
    )
    .layer(axum::middleware::from_fn_with_state(
        oteryn_web::chrome::Shell {
            registry: oteryn_ui::Registry::default(),
            sessions: oteryn_web::session::SessionLayer::new(pool.clone()),
        },
        oteryn_web::chrome::middleware,
    ));
    let get = |path: String| {
        app.clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
    };
    for (lang, other) in [("en", "pl"), ("pl", "en")] {
        for (filters, result) in [
            (
                "item=item%3Aore&level=5&floor=7&city=Town&rarity=125000&count=2&tab=creatures",
                "item:ore",
            ),
            (
                "creature=creature%3Arat&q=rat&tab=creatures",
                "creature:rat",
            ),
        ] {
            let response = get(format!("/{lang}/atlas/delivery?{filters}"))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let html = to_bytes(response.into_body(), 1_000_000).await.unwrap();
            let html = std::str::from_utf8(&html).unwrap();
            let footer = html.split_once("class=\"foot-langs\"").unwrap().1;
            let link = format!("/{other}/atlas/delivery?version={version}&{filters}");
            assert!(footer.contains(&format!(
                "href=\"{}\" lang=\"{other}\"",
                link.replace('&', "&#38;")
            )));
            let response = get(link).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let html = to_bytes(response.into_body(), 1_000_000).await.unwrap();
            let html = std::str::from_utf8(&html).unwrap();
            assert!(html.contains(&format!("lang=\"{other}\"")));
            assert!(html.contains(&format!("value=\"{result}\"")));
            assert!(html.contains(&format!("value=\"{version}\"")));
        }
        assert_eq!(
            get(format!("/{lang}/atlas/delivery?count=0"))
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            get(format!("/{lang}/atlas/delivery?version={}", Uuid::now_v7()))
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
    }
    sqlx::query("UPDATE world_active_version SET version_id=NULL")
        .execute(&pool)
        .await
        .unwrap();
    let missing = get(format!("/en/atlas/delivery?version={version}"))
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    let html = to_bytes(missing.into_body(), 100_000).await.unwrap();
    assert!(
        std::str::from_utf8(&html)
            .unwrap()
            .contains("This world version is unavailable.")
    );
    assert_eq!(
        get("/en/atlas/delivery".into()).await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    cleanup(pool, schema).await;
}

#[tokio::test]
async fn postgres_delivery_calculation_unavailable() {
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;
    let Some((pool, schema)) = database().await else {
        return;
    };
    sqlx::query("UPDATE world_entities SET data=$1 WHERE kind='Loot' AND key='loot:rat'")
        .bind(json!({"definition":{"algorithm":"IndependentBernoulliPpm","entries":[{"item":"item:ore","probability_ppm":1000001,"min_count":1,"max_count":1}]}}))
        .execute(&pool).await.unwrap();
    let app = router(
        pool.clone(),
        Options { enabled: true },
        oteryn_world::WorldOptions { enabled: true },
    );
    for (lang, message) in [
        ("en", "Try again later."),
        ("pl", "Spróbuj ponownie później."),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::get(format!("/{lang}/atlas/delivery?item=item%3Aore"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 503);
        assert_eq!(response.headers()["cache-control"], "no-store");
        let body = to_bytes(response.into_body(), 65536).await.unwrap();
        assert!(std::str::from_utf8(&body).unwrap().contains(message));
    }
    cleanup(pool, schema).await;
}
