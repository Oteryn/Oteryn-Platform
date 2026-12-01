#![allow(clippy::expect_used)]
use super::*;
use oteryn_playerdata::progress::{Bestiary, Boss};
fn definition() -> Definition {
    Definition {
        key: "rat".into(),
        revision: "r1".into(),
        class: "mammal".into(),
        difficulty: "easy".into(),
        stars: Some(1),
        thresholds: [1, 5, 10],
        points: Points::Charms(5),
    }
}
fn spawn() -> Spawn {
    Spawn {
        key: "nest".into(),
        creature: "rat".into(),
        cell: super::super::spawns::Cell {
            x: 100,
            y: 200,
            floor: 7,
        },
        policy: SpawnPolicy::Ordinary,
    }
}
fn progress(kills: u32) -> Payload {
    Payload::Bestiary(Bestiary {
        race_key: "rat".into(),
        race_definition_revision: "r1".into(),
        kill_count: kills,
        final_kill_threshold: 10,
        charm_points_awarded: if kills >= 10 { 5 } else { 0 },
    })
}
fn map(d: &[Definition], s: &[Spawn], p: &[Payload]) -> Result<Map> {
    build(d, s, p, &[], 20, &Filters::default(), 1000)
}
#[test]
fn progress_states_and_committed_points() {
    for (kills, state, points) in [
        (0, ProgressState::NotStarted, 0),
        (4, ProgressState::InProgress, 0),
        (11, ProgressState::Completed, 5),
    ] {
        let m = map(&[definition()], &[spawn()], &[progress(kills)]).expect("map");
        assert_eq!(m.entries[0].state, state);
        assert_eq!(m.entries[0].points, points);
    }
    assert!(
        map(&[definition()], &[spawn()], &[])
            .expect("unknown omitted")
            .entries
            .is_empty()
    );
}
#[test]
fn refuses_revision_mismatch_duplicates_and_bad_thresholds() {
    let mut d = definition();
    d.revision = "r2".into();
    assert!(matches!(
        map(&[d], &[spawn()], &[progress(1)]),
        Err(Error::Unavailable)
    ));
    assert!(map(&[definition()], &[spawn()], &[progress(1), progress(1)]).is_err());
    let mut d = definition();
    d.thresholds = [1, 1, 10];
    assert!(map(&[d], &[spawn()], &[progress(1)]).is_err());
    assert_eq!(
        Filters {
            stars: Some(6),
            ..Default::default()
        }
        .validate(),
        Err(Error::BadInput)
    );
}
#[test]
fn boss_stages_cooldowns_and_policy_privacy() {
    let mut d = definition();
    d.points = Points::BossStages([5, 10, 15]);
    let mut s = spawn();
    s.policy = SpawnPolicy::FixedAtReset {
        chance: ResetChance {
            numerator: 1,
            denominator: 4,
        },
    };
    let p = Payload::Boss(Boss {
        boss_key: "rat".into(),
        definition_revision: "r1".into(),
        kill_count: "5".into(),
        available_at_unix_ms: None,
        last_death_occurrence_id: None,
    });
    let m = map(&[d.clone()], &[s.clone()], std::slice::from_ref(&p)).expect("boss");
    assert_eq!(m.entries[0].points, 15);
    assert_eq!(m.entries[0].stage, 2);
    assert_eq!(m.entries[0].cooldown_remaining_ms, None);
    assert_eq!(
        m.entries[0].spawns[0].reset_chance,
        Some(ResetChance {
            numerator: 1,
            denominator: 4
        })
    );
    for policy in [
        SpawnPolicy::Room,
        SpawnPolicy::Encounter,
        SpawnPolicy::Unknown,
        SpawnPolicy::Ordinary,
        SpawnPolicy::FixedAtReset {
            chance: ResetChance {
                numerator: 1,
                denominator: 0,
            },
        },
    ] {
        s.policy = policy;
        assert!(
            map(
                std::slice::from_ref(&d),
                std::slice::from_ref(&s),
                std::slice::from_ref(&p)
            )
            .expect("hidden")
            .entries
            .is_empty()
        );
    }
}
#[test]
fn recommendations_filters_and_grouped_locations() {
    let rates = [Pace {
        creature: "rat".into(),
        min_level: 10,
        max_level: 30,
        kills_per_hour: 3.0,
    }];
    let m = build(
        &[definition()],
        &[spawn(), spawn()],
        &[progress(4)],
        &rates,
        20,
        &Filters::default(),
        1000,
    )
    .expect("recommendation");
    assert_eq!(m.recommendations, vec!["rat"]);
    assert_eq!(m.entries[0].estimated_hours, Some(2.0));
    assert_eq!(m.entries[0].spawns.len(), 2);
    let filters = Filters {
        class: Some("other".into()),
        difficulty: Some("easy".into()),
        ..Default::default()
    };
    let other = Definition {
        key: "other-creature".into(),
        class: "other".into(),
        difficulty: "hard".into(),
        ..definition()
    };
    assert!(
        build(
            &[definition(), other],
            &[spawn()],
            &[progress(1)],
            &rates,
            20,
            &filters,
            1000,
        )
        .expect("filtered")
        .entries
        .is_empty()
    );
    assert!(
        build(
            &[definition()],
            &[spawn()],
            &[progress(1)],
            &rates,
            1,
            &Filters::default(),
            1000
        )
        .expect("level")
        .recommendations
        .is_empty()
    );
}
struct Source {
    owner: Uuid,
    character: Uuid,
    observed: u64,
    world_observed: u64,
}
impl web::Source for Source {
    fn load_owned(
        &self,
        _: Uuid,
        _: Uuid,
        _: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<web::Snapshot>> + Send + '_>>
    {
        Box::pin(async {
            Ok(web::Snapshot {
                world_version_id: Uuid::from_u128(0x01900000_0000_7000_8000_000000000001),
                world_version: "857f15f376907c592bb28d854fccff18a15cdf87".into(),
                account: self.owner,
                character: self.character,
                observed_at_ms: self.observed,
                world_observed_at_ms: self.world_observed,
                baseline_complete: true,
                level: 20,
                definitions: vec![definition()],
                spawns: vec![spawn()],
                progress: vec![progress(4)],
                pace: vec![Pace {
                    creature: "rat".into(),
                    min_level: 10,
                    max_level: 30,
                    kills_per_hour: 3.0,
                }],
            })
        })
    }
}
#[tokio::test]
async fn actor_to_localized_page_refuses_other_owner_stale_and_bad_input() {
    let source = Source {
        owner: Uuid::now_v7(),
        character: Uuid::now_v7(),
        observed: 1000,
        world_observed: 1000,
    };
    for lang in ["pl", "en"] {
        let html = web::show(
            &source,
            source.owner,
            source.character,
            lang,
            &Filters::default(),
            1000,
        )
        .await
        .expect("page");
        if let Ok(directory) = std::env::var("PORTAL_BESTIARY_TEST_OUTPUT") {
            std::fs::write(
                std::path::Path::new(&directory).join(format!("bestiary-{lang}.html")),
                &html,
            )
            .expect("synthetic browser fixture");
        }
        assert!(html.contains("viewport"));
        assert!(html.contains("100, 200, 7"));
        assert!(html.contains("href=\"#creature-0\""));
        assert!(html.contains("id=\"creature-0\""));
        assert!(html.contains(if lang == "en" {
            "In progress"
        } else {
            "W trakcie"
        }));
    }
    assert!(matches!(
        web::show(
            &source,
            Uuid::now_v7(),
            source.character,
            "en",
            &Filters::default(),
            1000
        )
        .await,
        Err(Error::Denied)
    ));
    assert!(matches!(
        web::show(
            &source,
            source.owner,
            source.character,
            "en",
            &Filters::default(),
            11001
        )
        .await,
        Err(Error::Unavailable)
    ));
    assert!(matches!(
        web::show(
            &source,
            source.owner,
            source.character,
            "de",
            &Filters::default(),
            1000
        )
        .await,
        Err(Error::BadInput)
    ));
}
#[tokio::test]
async fn page_requires_current_world_evidence_even_with_current_progress() {
    let source = Source {
        owner: Uuid::now_v7(),
        character: Uuid::now_v7(),
        observed: 11_001,
        world_observed: 1000,
    };
    assert!(matches!(
        web::show(
            &source,
            source.owner,
            source.character,
            "en",
            &Filters::default(),
            11_001
        )
        .await,
        Err(Error::Unavailable)
    ));
}

#[tokio::test]
async fn disabled_route_is_absent() {
    use tower::ServiceExt;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://localhost/unused")
        .expect("lazy pool");
    let source = Source {
        owner: Uuid::now_v7(),
        character: Uuid::now_v7(),
        observed: 1000,
        world_observed: 1000,
    };
    let response = web::router(pool, false, std::sync::Arc::new(source))
        .oneshot(
            axum::http::Request::builder()
                .uri("/en/atlas/bestiary/01934f10-7c04-7001-805b-3b1122334401")
                .body(axum::body::Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), axum::http::StatusCode::NOT_FOUND);
}
#[tokio::test]
async fn postgres_journal_baseline_and_owner_refusal() {
    use oteryn_playerdata::progress::{Flags, Subject, Watermark};
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("Skipping T86 PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
        return;
    };
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .expect("PostgreSQL");
    let schema = format!("t86_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&pool)
        .await
        .expect("schema");
    sqlx::query(sqlx::AssertSqlSafe(format!("SET search_path TO {schema}")))
        .execute(&pool)
        .await
        .expect("search path");
    sqlx::raw_sql(include_str!(
        "../../../../migrations/20261105230113_t77_progress.sql"
    ))
    .execute(&pool)
    .await
    .expect("T77 migration");
    struct Trust(Uuid);
    impl Authority for Trust {
        fn permits(&self, s: Subject<'_>) -> bool {
            s.account == self.0 && s.epoch == "1" && s.recovery == "1"
        }
        fn source(&self) -> &str {
            "oteryn:journal:primary"
        }
        fn catalog_accepts(&self, _: &str, _: &Payload) -> bool {
            true
        }
    }
    let account = Uuid::now_v7();
    let character = Uuid::now_v7();
    let trust = Trust(account);
    let store = ProgressStore::new(
        pool.clone(),
        Flags {
            ingest: true,
            read: true,
        },
        vec!["bestiary".into(), "boss_cooldown".into()],
    );
    assert!(
        journal(
            &store,
            Actor::Owner(account),
            account,
            character,
            &trust,
            1000
        )
        .await
        .is_err()
    );
    // SOURCE: synthetic G-11 revision 2 bestiary envelope, no copied character data.
    let mut record: oteryn_playerdata::progress::Record =
        serde_json::from_value(serde_json::json!({
            "contract_version":1,"operation":"PublishGameJournalProgressV1",
            "source_authority":trust.source(),"account_id":account,"character_id":character,
            "world_id":Uuid::now_v7(),"projection_revision":"1","projection_epoch":"1",
            "recovery_generation":"1","family":"bestiary","source_revision":"1",
            "record_id":Uuid::now_v7(),"entity_key":"rat","character_revision":"1",
            "occurred_at_unix_ms":"1000","record_kind":"UPSERT",
            "payload":{"race_key":"rat","race_definition_revision":"r1","kill_count":10,
                "final_kill_threshold":10,"charm_points_awarded":5}
        }))
        .expect("synthetic G-11 envelope");
    assert!(matches!(
        store
            .ingest(
                &serde_json::to_vec(&record).expect("noncanonical record"),
                &trust
            )
            .await,
        Err(oteryn_playerdata::progress::Error::BadInput)
    ));
    record.payload = Some(
        serde_json::value::RawValue::from_string(
            serde_json::to_string(&progress(10)).expect("canonical payload"),
        )
        .expect("raw payload"),
    );
    store
        .ingest(&serde_json::to_vec(&record).expect("record"), &trust)
        .await
        .expect("committed progress");
    for family in ["bestiary", "boss_cooldown"] {
        let w = Watermark {
            contract_version: 1,
            operation: "PublishGameJournalProgressWatermarkV1".into(),
            source_authority: trust.source().into(),
            account_id: account,
            projection_epoch: "1".into(),
            recovery_generation: "1".into(),
            family: family.into(),
            complete_through: if family == "bestiary" { "1" } else { "0" }.into(),
            observed_at_unix_ms: "1000".into(),
            baseline_complete: true,
        };
        store
            .watermark(&serde_json::to_vec(&w).expect("watermark"), &trust, 1000)
            .await
            .expect("baseline");
    }
    let rows = journal(
        &store,
        Actor::Owner(account),
        account,
        character,
        &trust,
        1000,
    )
    .await
    .expect("private progress");
    let m = map(&[definition()], &[spawn()], &rows).expect("journal to map");
    assert_eq!(m.entries[0].state, ProgressState::Completed);
    assert_eq!(m.entries[0].points, 5);
    assert!(matches!(
        journal(
            &store,
            Actor::Owner(Uuid::now_v7()),
            account,
            character,
            &trust,
            1000
        )
        .await,
        Err(Error::Denied)
    ));
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&pool)
        .await
        .expect("cleanup");
    pool.close().await;
}

#[test]
fn fixed_boss_wire_ratios_are_exact_and_closed() {
    // SOURCE: small policy shape from Game @857f15f376907c592bb28d854fccff18a15cdf87,
    // content/world/spawns/spawns-boss-spawn1.json. No provenance or live state copied.
    let p =
        serde_json::json!({"boss_policy":{"at_reset":{"chance":{"numerator":1,"denominator":50}}}});
    assert!(matches!(
        spawn_policy(&p),
        SpawnPolicy::FixedAtReset {
            chance: ResetChance {
                numerator: 1,
                denominator: 50
            }
        }
    ));
    for chance in [
        serde_json::json!({"numerator":1,"denominator":0}),
        serde_json::json!({"numerator":2,"denominator":1}),
        serde_json::json!({"numerator":1,"denominator":9223372036854775808_u64}),
        serde_json::json!({"numerator":0.5,"denominator":1}),
    ] {
        assert!(matches!(
            spawn_policy(&serde_json::json!({"boss_policy":{"at_reset":{"chance":chance}}})),
            SpawnPolicy::Unknown
        ));
    }
    assert!(matches!(
        spawn_policy(
            &serde_json::json!({"boss_policy":{"at_reset":{"chance":{"numerator":0,"denominator":1}}}})
        ),
        SpawnPolicy::FixedAtReset { .. }
    ));
    assert!(matches!(
        spawn_policy(
            &serde_json::json!({"boss_policy":{"at_reset":{"chance":{"numerator":1,"denominator":50},"spawned_today":true}}})
        ),
        SpawnPolicy::Unknown
    ));
    assert!(matches!(
        spawn_policy(&serde_json::json!({"boss_policy":{"respawn":{"min_s":1,"max_s":2}}})),
        SpawnPolicy::Unknown
    ));
    assert!(matches!(
        spawn_policy(&serde_json::json!({"respawn_ms":1000})),
        SpawnPolicy::Ordinary
    ));
    assert!(matches!(
        spawn_policy(&serde_json::json!({})),
        SpawnPolicy::Unknown
    ));
}

#[test]
fn filter_options_must_belong_to_the_qualified_catalogue() {
    let filters = Filters {
        class: Some("unknown".into()),
        ..Default::default()
    };
    assert!(matches!(
        build(
            &[definition()],
            &[spawn()],
            &[progress(4)],
            &[],
            20,
            &filters,
            1000
        ),
        Err(Error::BadInput)
    ));
}

#[tokio::test]
async fn enabled_bestiary_landing_exposes_the_signed_out_state() {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode, header},
    };
    use std::sync::Arc;
    use tower::ServiceExt;

    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://localhost/unused")
        .expect("lazy pool");
    let mut registry = oteryn_ui::Registry::default();
    registry.login = true;
    registry.section(
        true,
        "wiki-places",
        "shell-wiki-places",
        "wiki/places",
        oteryn_ui::Group::World,
        false,
    );
    let chrome = registry.chrome("en", "/en/atlas/bestiary", oteryn_ui::Account::Anonymous);
    let response = web::router(
        pool,
        true,
        Arc::new(Source {
            owner: Uuid::now_v7(),
            character: Uuid::now_v7(),
            observed: 1000,
            world_observed: 1000,
        }),
    )
    .layer(axum::Extension(chrome))
    .oneshot(
        Request::builder()
            .uri("/en/atlas/bestiary")
            .body(Body::empty())
            .expect("request"),
    )
    .await
    .expect("landing");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CACHE_CONTROL],
        "private, no-store"
    );
    let body = to_bytes(response.into_body(), 100_000).await.expect("body");
    let html = std::str::from_utf8(&body).expect("html");
    assert!(html.contains("href=\"/en/login\""));
    assert!(html.contains("href=\"/en/wiki/places\""));
}

#[tokio::test]
async fn postgres_owner_map_marks_progress_only_for_matching_publication()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    use crate::{
        tiles::{Bounds, Level, Manifest, Tile},
        web::Viewer,
    };
    use axum::{
        Extension,
        body::{Body, to_bytes},
        http::{Request, StatusCode, header},
    };
    use oteryn_world::{WorldOptions, WorldStore};
    use sha2::{Digest, Sha256};
    use std::sync::Arc;
    use tower::ServiceExt;

    struct Fixture {
        owner: Uuid,
        character: Uuid,
        complete: bool,
        publication: Uuid,
        commit: String,
    }

    impl web::Source for Fixture {
        fn load_owned(
            &self,
            _: Uuid,
            _: Uuid,
            now: u64,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<web::Snapshot>> + Send + '_>>
        {
            Box::pin(async move {
                let mut definitions = Vec::new();
                let mut spawns = Vec::new();
                let mut progress = Vec::new();
                for (key, x, kills) in [("rat", 100, 10), ("wolf", 125, 4), ("troll", 150, 0)] {
                    let mut point = spawn();
                    point.key = format!("{key}-site");
                    point.creature = key.into();
                    point.cell.x = x;
                    spawns.push(point);
                    definitions.push(Definition {
                        key: key.into(),
                        ..definition()
                    });
                    let Payload::Bestiary(mut record) = self::progress(kills) else {
                        return Err(Error::Unavailable);
                    };
                    record.race_key = key.into();
                    progress.push(Payload::Bestiary(record));
                }
                Ok(web::Snapshot {
                    world_version_id: self.publication,
                    world_version: self.commit.clone(),
                    account: self.owner,
                    character: self.character,
                    observed_at_ms: now,
                    world_observed_at_ms: now,
                    baseline_complete: self.complete,
                    level: 20,
                    definitions,
                    spawns,
                    progress,
                    pace: vec![],
                })
            })
        }
    }

    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("SKIPPED PostgreSQL bestiary overlay: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    let schema = format!("bestiary_overlay_{}", Uuid::now_v7().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&pool)
        .await?;
    sqlx::query(sqlx::AssertSqlSafe(format!("SET search_path TO {schema}")))
        .execute(&pool)
        .await?;
    oteryn_db::migrate(&pool).await?;

    let owner = Uuid::now_v7();
    let other = Uuid::now_v7();
    let character = Uuid::now_v7();
    let version_id = Uuid::now_v7();
    let commit = "a".repeat(40);
    let owner_token = "a".repeat(64);
    let other_token = "b".repeat(64);
    for (account, token) in [(owner, &owner_token), (other, &other_token)] {
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale) VALUES ($1,$2,'test-only','active','en')")
            .bind(account).bind(format!("{account}@example.invalid")).execute(&pool).await?;
        sqlx::query("INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,csrf_token,idle_expires_at,absolute_expires_at) VALUES ($1,$2,'test',$3,now()+interval '1 hour',now()+interval '1 day')")
            .bind(Sha256::digest(token.as_bytes()).to_vec()).bind(account).bind("c".repeat(64)).execute(&pool).await?;
    }
    sqlx::query("INSERT INTO world_versions(id,source_commit,status) VALUES ($1,$2,'ready')")
        .bind(version_id)
        .bind(&commit)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE world_active_version SET version_id=$1")
        .bind(version_id)
        .execute(&pool)
        .await?;

    let dir = tempfile::tempdir()?;
    let floor_dir = dir.path().join(&commit).join("7");
    std::fs::create_dir_all(floor_dir.join("0/0"))?;
    let tile = floor_dir.join("0/0/0.webp");
    image::RgbaImage::from_pixel(256, 256, image::Rgba([38, 55, 71, 255]))
        .save_with_format(&tile, image::ImageFormat::WebP)?;
    let manifest = Manifest {
        format_version: 1,
        world_version: commit.clone(),
        floor: 7,
        tile_size: 256,
        bounds: Bounds {
            min_x: 0,
            min_y: 0,
            max_x: 256,
            max_y: 256,
        },
        levels: vec![Level {
            z: 0,
            width: 256,
            height: 256,
            columns: 1,
            rows: 1,
        }],
        tiles: vec![Tile {
            path: "0/0/0.webp".into(),
            sha256: format!("{:x}", Sha256::digest(std::fs::read(&tile)?)),
        }],
    };
    std::fs::write(
        floor_dir.join("manifest.json"),
        serde_json::to_vec(&manifest)?,
    )?;
    let viewer = Viewer {
        enabled: true,
        directory: dir.path().into(),
        world: WorldStore::new(pool.clone(), WorldOptions { enabled: true }),
    };

    let mut qualified = None;
    let different_id = Uuid::now_v7();
    sqlx::query("INSERT INTO world_versions(id,source_commit,status) VALUES ($1,$2,'ready')")
        .bind(different_id)
        .bind(&commit)
        .execute(&pool)
        .await?;
    let different_commit = "b".repeat(40);
    for (token, complete, publication, source_commit, expected, overlay) in [
        (
            &owner_token,
            true,
            version_id,
            &commit,
            StatusCode::OK,
            true,
        ),
        (
            &other_token,
            true,
            version_id,
            &commit,
            StatusCode::FORBIDDEN,
            false,
        ),
        (
            &owner_token,
            false,
            version_id,
            &commit,
            StatusCode::SERVICE_UNAVAILABLE,
            false,
        ),
        (
            &owner_token,
            true,
            version_id,
            &different_commit,
            StatusCode::OK,
            false,
        ),
        (
            &owner_token,
            true,
            different_id,
            &commit,
            StatusCode::OK,
            false,
        ),
    ] {
        let app = web::router(
            pool.clone(),
            true,
            Arc::new(Fixture {
                owner,
                character,
                complete,
                publication,
                commit: source_commit.clone(),
            }),
        )
        .layer(Extension(viewer.clone()));
        let response = app.oneshot(
            Request::get(format!("/en/atlas/bestiary/{character}?class=&difficulty=&stars=&x=125&y=200&z=7&zoom=0"))
                .header(header::COOKIE, format!("{}={token}", oteryn_web::session::COOKIE_NAME))
                .body(Body::empty())?,
        ).await?;
        assert_eq!(response.status(), expected);
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "private, no-store"
        );
        assert_eq!(response.headers()[header::VARY], "Cookie");
        let response_csp = response
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .map_or(Ok(""), |value| value.to_str())?;
        let has_nonce = response_csp.contains("nonce-");
        let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
        if overlay {
            assert!(has_nonce);
            qualified = Some(html);
        } else {
            assert!(!html.contains("id=\"bestiary-overlay\""));
        }
    }

    let source = Arc::new(Fixture {
        owner,
        character,
        complete: true,
        publication: version_id,
        commit: commit.clone(),
    });
    for enabled in [false, true] {
        let mut registry = oteryn_ui::Registry::default();
        registry.login = true;
        registry.section(
            enabled,
            "wiki-places",
            "shell-wiki-places",
            "wiki/places",
            oteryn_ui::Group::World,
            false,
        );
        let viewer = Viewer {
            enabled,
            ..viewer.clone()
        };
        for lang in ["pl", "en"] {
            let landing = format!("/{lang}/atlas/bestiary");
            let path = format!("{landing}/{character}");
            let chrome = registry.chrome(
                lang,
                &path,
                oteryn_ui::Account::SignedIn {
                    csrf: "c".repeat(64),
                    passkeys_eligible: false,
                },
            );
            let app = web::router(pool.clone(), true, source.clone())
                .layer(Extension(viewer.clone()))
                .layer(Extension(chrome.clone()));
            let request = |path: &str, token: &str| {
                Request::get(path)
                    .header(
                        header::COOKIE,
                        format!("{}={token}", oteryn_web::session::COOKIE_NAME),
                    )
                    .body(Body::empty())
            };
            let owner_page = app.clone().oneshot(request(&path, &owner_token)?).await?;
            assert_eq!(owner_page.status(), StatusCode::OK);
            let html =
                String::from_utf8(to_bytes(owner_page.into_body(), 100_000).await?.to_vec())?;
            assert_eq!(
                html.contains(&format!("href=\"/{lang}/wiki/places\"")),
                enabled
            );
            assert_eq!(html.contains(&format!("href=\"/{lang}/atlas?x=")), enabled);
            assert!(html.contains("100, 200, 7"));
            let invalid = app
                .oneshot(request(&format!("{path}?x=125"), &owner_token)?)
                .await?;
            assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);

            let disabled =
                web::router(pool.clone(), false, source.clone()).layer(Extension(chrome));
            let response = disabled
                .clone()
                .oneshot(request(&landing, &owner_token)?)
                .await?;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
            assert!(!html.contains(&format!("href=\"/{lang}/login\"")));
            assert_eq!(
                disabled
                    .oneshot(request(&path, &owner_token)?)
                    .await?
                    .status(),
                StatusCode::NOT_FOUND
            );
        }
    }

    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&pool)
        .await?;
    pool.close().await;
    let html = qualified.ok_or("missing owner response")?;
    assert!(html.contains("/static/atlas/viewer.js"));
    assert!(html.contains("&#34;x&#34;:125"));
    if let Ok(directory) = std::env::var("PORTAL_BESTIARY_TEST_OUTPUT") {
        let directory = std::path::Path::new(&directory);
        std::fs::write(directory.join("bestiary-map.html"), &html)?;
        std::fs::copy(tile, directory.join("bestiary-tile.webp"))?;
    }
    let (_, overlay) = html
        .split_once("id=\"bestiary-overlay\"")
        .ok_or("missing map overlay")?;
    let (overlay, _) = overlay.split_once("</ul>").ok_or("missing marker list")?;
    for (creature, label, colour) in [
        ("rat", "Completed", "#93e5ab"),
        ("wolf", "In progress", "#ffdc78"),
        ("troll", "Not started", "#b7c4d1"),
    ] {
        assert!(
            overlay.split("</li>").any(|marker| {
                marker.contains(creature) && marker.contains(label) && marker.contains(colour)
            }),
            "missing {label} marker for {creature}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn disabled_bestiary_landing_does_not_offer_sign_in() {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode, header},
    };
    use std::sync::Arc;
    use tower::ServiceExt;

    let pool = oteryn_db::lazy_pool("postgres://localhost/unused").expect("lazy pool");
    let source = Arc::new(Source {
        owner: Uuid::now_v7(),
        character: Uuid::now_v7(),
        observed: 1000,
        world_observed: 1000,
    });
    for enabled in [false, true] {
        for login_mounted in [false, true] {
            for lang in ["pl", "en"] {
                let chrome = oteryn_ui::Chrome {
                    login_mounted,
                    ..Default::default()
                };
                let app = web::router(pool.clone(), enabled, source.clone())
                    .layer(axum::Extension(chrome));
                let path = format!("/{lang}/atlas/bestiary");
                let response = app
                    .clone()
                    .oneshot(Request::get(&path).body(Body::empty()).expect("request"))
                    .await
                    .expect("landing");
                let sign_in = enabled && login_mounted;
                assert_eq!(
                    response.status(),
                    if sign_in {
                        StatusCode::OK
                    } else {
                        StatusCode::SERVICE_UNAVAILABLE
                    }
                );
                assert_eq!(
                    response.headers()[header::CACHE_CONTROL],
                    "private, no-store"
                );
                let html = String::from_utf8(
                    to_bytes(response.into_body(), 100_000)
                        .await
                        .expect("body")
                        .to_vec(),
                )
                .expect("html");
                assert_eq!(html.contains(&format!("href=\"/{lang}/login\"")), sign_in);
                let invalid = app
                    .oneshot(
                        Request::get(format!("{path}?unknown=1"))
                            .body(Body::empty())
                            .expect("request"),
                    )
                    .await
                    .expect("landing");
                assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
            }
        }
    }
}

#[tokio::test]
async fn bestiary_landing_only_links_to_enabled_places() {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use oteryn_ui::{Account, Group, Registry};
    use std::sync::Arc;
    use tower::ServiceExt;

    let pool = oteryn_db::lazy_pool("postgres://localhost/unused").expect("lazy pool");
    let source = Arc::new(Source {
        owner: Uuid::now_v7(),
        character: Uuid::now_v7(),
        observed: 1000,
        world_observed: 1000,
    });
    for places in [false, true] {
        let mut registry = Registry::default();
        registry.login = true;
        registry.section(
            places,
            "wiki-places",
            "shell-wiki-places",
            "wiki/places",
            Group::World,
            false,
        );
        for lang in ["pl", "en"] {
            let path = format!("/{lang}/atlas/bestiary");
            let response = web::router(pool.clone(), true, source.clone())
                .layer(axum::Extension(registry.chrome(
                    lang,
                    &path,
                    Account::Anonymous,
                )))
                .oneshot(Request::get(path).body(Body::empty()).expect("request"))
                .await
                .expect("landing");
            assert_eq!(response.status(), StatusCode::OK);
            let html = String::from_utf8(
                to_bytes(response.into_body(), 100_000)
                    .await
                    .expect("body")
                    .to_vec(),
            )
            .expect("html");
            assert_eq!(
                html.contains(&format!("href=\"/{lang}/wiki/places\"")),
                places
            );
        }
    }
}
