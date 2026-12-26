#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::http::{router, router_with_body_deadline};
use super::*;
use crate::catalog::CatalogStore;
use crate::catalog_fixture::{self, Fixture};
use axum::{
    Router,
    body::{Body, Bytes, HttpBody, to_bytes},
    extract::Request,
    http::{StatusCode, header},
    response::Response,
};
use http_body_util::{BodyExt, Full};
use oteryn_internal_api::guard::VerifiedClient;
use serde_json::{Value, json};
use sqlx::postgres::PgPoolOptions;
use std::{
    collections::HashMap,
    convert::Infallible,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};
use tokio::sync::oneshot;
use tower::ServiceExt;

const PRIMARY: &str = "019ad000-0000-7000-8000-000000000001";
const SECOND: &str = "019ad000-0000-7000-8000-000000000002";
const OTHER: &str = "019ad000-0000-7000-8000-000000000003";
const SAN: &str = "game-one.test";

fn id(value: &str) -> Uuid {
    Uuid::parse_str(value).unwrap()
}

fn publishers(epoch: &str) -> Value {
    json!([
        {"publisher_id":"one","san":SAN,"worlds":[PRIMARY,SECOND],"authority_epoch":epoch,
         "ruleset_id":"oteryn:ruleset.reference_v1","content_profile_id":"oteryn:profile.reference_v1"},
        {"publisher_id":"two","san":"game-two.test","worlds":[OTHER],"authority_epoch":epoch,
         "ruleset_id":"oteryn:ruleset.reference_v1","content_profile_id":"oteryn:profile.reference_v1"}
    ])
}

fn values() -> HashMap<&'static str, String> {
    HashMap::from([
        ("OTERYN_ENV", "testing".into()),
        ("APP_ENV", "testing".into()),
        (ENABLED, "true".into()),
        (PUBLISHERS, publishers("native-epoch-1").to_string()),
        (PRIMARY_WORLD, PRIMARY.into()),
        ("OTERYN_WORLD_CATALOG_PUBLICATION_ENABLED", "true".into()),
    ])
}

fn load(
    values: &HashMap<&'static str, String>,
) -> std::result::Result<Option<Settings>, ConfigError> {
    Settings::from_lookup(|key| values.get(key).cloned())
}

fn settings() -> Settings {
    load(&values()).unwrap().unwrap()
}

fn fixture(revision: char) -> Fixture {
    let mut source = catalog_fixture::supported_source();
    source["source_revision"] = revision.to_string().repeat(40).into();
    catalog_fixture::emit(source)
}

fn declared(fixture: &Fixture, worlds: &[&str], sequence: i64) -> Declared {
    Declared {
        worlds: worlds.iter().map(|world| id(world)).collect(),
        source_revision: fixture.text("source_revision"),
        artifact_sha256: fixture.sha256(),
        sequence,
    }
}

#[test]
fn absent_in_production_and_while_off() {
    for (key, value) in [
        ("OTERYN_ENV", "production"),
        ("APP_ENV", "production"),
        (ENABLED, "false"),
    ] {
        let mut values = values();
        values.insert(key, value.into());
        assert!(load(&values).unwrap().is_none(), "{key}={value}");
    }
    let mut missing = values();
    missing.remove(ENABLED);
    assert!(load(&missing).unwrap().is_none());
}

#[test]
fn bad_configuration_is_refused() {
    let entry = publishers("native-epoch-1")[0].clone();
    let with = |key: &str, value: Value| {
        let mut entry = entry.clone();
        entry[key] = value;
        json!([entry]).to_string()
    };
    let other = |key: &str| {
        let mut second = publishers("native-epoch-1")[1].clone();
        second[key] = entry[key].clone();
        json!([entry, second]).to_string()
    };
    for list in [
        String::new(),
        "[]".into(),
        "{}".into(),
        with("unknown", json!(1)),
        with("san", json!("Upper.test")),
        with("worlds", json!([])),
        with("worlds", json!([PRIMARY, PRIMARY])),
        with("worlds", json!(["not-a-world"])),
        with("publisher_id", json!("")),
        with("ruleset_id", json!("missing-namespace")),
        other("publisher_id"),
        other("san"),
        other("worlds"),
    ] {
        let mut values = values();
        values.insert(PUBLISHERS, list.clone());
        assert!(load(&values).is_err(), "{list}");
    }
    for (key, value) in [
        (PRIMARY_WORLD, "019ad000-0000-7000-8000-00000000000f"),
        (PRIMARY_WORLD, ""),
        (MAX_BYTES, "0"),
        (MAX_BYTES, "268435457"),
        ("OTERYN_WORLD_CATALOG_FILE", "/pinned"),
        ("OTERYN_WORLD_CATALOG_URL", "https://pinned.test"),
    ] {
        let mut values = values();
        values.insert(key, value.into());
        assert!(load(&values).is_err(), "{key}={value}");
    }
}

#[test]
fn an_unallocated_epoch_needs_the_test_setting() {
    let mut values = values();
    values.insert(PUBLISHERS, publishers(UNALLOCATED_EPOCH).to_string());
    assert!(load(&values).is_err());
    values.insert(ALLOW_UNALLOCATED, "false".into());
    assert!(load(&values).is_err());
    values.insert(ALLOW_UNALLOCATED, "true".into());
    assert!(load(&values).unwrap().is_some());
}

/// A body that records whether anything read it.
fn watched(bytes: Vec<u8>) -> (Body, Arc<AtomicBool>) {
    let read = Arc::new(AtomicBool::new(false));
    let seen = read.clone();
    let body = Full::new(Bytes::from(bytes)).map_frame(move |frame| {
        seen.store(true, Ordering::SeqCst);
        frame
    });
    (Body::new(body), read)
}

fn request(san: &str, declared: &Declared, body: Body) -> Request {
    let worlds: Vec<String> = declared.worlds.iter().map(Uuid::to_string).collect();
    let mut request = Request::post(super::http::ROUTE)
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-oteryn-artifact-sha256", &declared.artifact_sha256)
        .header("x-oteryn-game-revision", &declared.source_revision)
        .header("x-oteryn-deployment-sequence", declared.sequence)
        .header("x-oteryn-world-ids", worlds.join(","))
        .body(body)
        .unwrap();
    request
        .extensions_mut()
        .insert(VerifiedClient::from_verified_tls13_http11(
            Identity::dns_san(san).unwrap(),
        ));
    request
}

async fn call(app: &Router, request: Request) -> (StatusCode, Vec<u8>) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    (status, body.to_vec())
}

#[tokio::test]
async fn refusals_happen_before_the_body_is_read() {
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://localhost/unused")
        .unwrap();
    let app = router(pool.clone(), settings()).unwrap();
    let artifact = fixture('a');
    let good = declared(&artifact, &[PRIMARY], 100);
    let mut future = good.clone();
    future.sequence = i64::MAX;
    for (san, declared, expected) in [
        ("game-unknown.test", good.clone(), StatusCode::UNAUTHORIZED),
        (
            SAN,
            declared(&artifact, &[OTHER], 100),
            StatusCode::FORBIDDEN,
        ),
        ("game-two.test", good.clone(), StatusCode::FORBIDDEN),
        (SAN, future, StatusCode::BAD_REQUEST),
    ] {
        let (body, read) = watched(artifact.bytes.clone());
        let (status, bytes) = call(&app, request(san, &declared, body)).await;
        assert_eq!(status, expected, "{san}");
        assert!(bytes.is_empty());
        assert!(!read.load(Ordering::SeqCst), "{san}");
    }
    let (body, read) = watched(artifact.bytes.clone());
    let mut oversize = request(SAN, &good, body);
    oversize
        .headers_mut()
        .insert(header::CONTENT_LENGTH, "67108865".parse().unwrap());
    assert_eq!(call(&app, oversize).await.0, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(!read.load(Ordering::SeqCst));

    let mut small = values();
    small.insert(MAX_BYTES, "4".into());
    let app = router(pool, load(&small).unwrap().unwrap()).unwrap();
    let (body, _) = watched(artifact.bytes.clone());
    assert_eq!(
        call(&app, request(SAN, &good, body)).await.0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
}

struct Database {
    root: PgPool,
    pool: PgPool,
    schema: String,
}
impl Database {
    async fn open() -> Option<Self> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIPPED catalog push PostgreSQL test: PORTAL_TEST_DATABASE_URL unset");
            return None;
        };
        let root = PgPool::connect(&url).await.unwrap();
        let schema = format!("catalog_push_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&root)
            .await
            .unwrap();
        let search = schema.clone();
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .after_connect(move |connection, _| {
                let search = search.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path',$1,false)")
                        .bind(search)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .unwrap();
        oteryn_db::migrate(&pool).await.unwrap();
        Some(Self { root, pool, schema })
    }
    async fn close(self) {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.root, &self.schema)
            .await
            .unwrap();
        self.root.close().await;
    }
    async fn push(
        &self,
        settings: &Settings,
        fixture: &Fixture,
        worlds: &[&str],
        sequence: i64,
    ) -> Result<Outcome> {
        let publisher = &settings.publishers()[usize::from(worlds.contains(&OTHER))];
        publish_artifact(
            &self.pool,
            settings,
            publisher,
            fixture.bytes.clone(),
            &declared(fixture, worlds, sequence),
        )
        .await
        .map(|(outcome, snapshot)| {
            assert_eq!(snapshot, fixture.text("snapshot_id"));
            outcome
        })
    }
    async fn active(&self) -> Option<String> {
        sqlx::query_scalar("SELECT snapshot_id FROM world_catalog_publication WHERE singleton")
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
    async fn stored(&self) -> (i64, i64) {
        sqlx::query_as(
            "SELECT (SELECT count(*) FROM world_catalog_candidates),
                    (SELECT count(*) FROM world_content_deployments)",
        )
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }
}

#[tokio::test]
async fn deployments_order_publications_and_move_the_wiki() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let settings = settings();
    let (a, b, c) = (fixture('a'), fixture('b'), fixture('c'));
    let snapshot = |fixture: &Fixture| Some(fixture.text("snapshot_id"));

    // A refused publication stores nothing.
    let mut wrong_digest = declared(&a, &[PRIMARY], 100);
    wrong_digest.artifact_sha256 = "0".repeat(64);
    let mut wrong_revision = declared(&a, &[PRIMARY], 100);
    wrong_revision.source_revision = "f".repeat(40);
    let mut other_epoch = values();
    other_epoch.insert(PUBLISHERS, publishers("native-epoch-2").to_string());
    let other_epoch = load(&other_epoch).unwrap().unwrap();
    for (settings, declared, expected) in [
        (&settings, wrong_digest, Error::IntegrityMismatch),
        (&settings, wrong_revision, Error::ProvenanceConflict),
        (
            &other_epoch,
            declared(&a, &[PRIMARY], 100),
            Error::ProvenanceConflict,
        ),
        (
            &settings,
            declared(&a, &[OTHER], 100),
            Error::ProvenanceConflict,
        ),
    ] {
        let result = publish_artifact(
            &db.pool,
            settings,
            &settings.publishers()[0],
            a.bytes.clone(),
            &declared,
        )
        .await;
        assert_eq!(result.unwrap_err(), expected);
    }
    assert_eq!(db.stored().await, (0, 0));

    // A world that is not primary only records.
    assert_eq!(
        db.push(&settings, &a, &[OTHER], 50).await,
        Ok(Outcome::Recorded)
    );
    assert_eq!(db.active().await, None);
    assert_eq!(
        db.push(&settings, &a, &[PRIMARY, SECOND], 100).await,
        Ok(Outcome::Activated)
    );
    assert_eq!(db.active().await, snapshot(&a));
    assert_eq!(
        db.push(&settings, &a, &[PRIMARY, SECOND], 100).await,
        Ok(Outcome::Unchanged)
    );
    assert_eq!(
        db.push(&settings, &b, &[PRIMARY], 100).await,
        Err(Error::ProvenanceConflict)
    );
    assert_eq!(
        db.push(&settings, &b, &[PRIMARY], 200).await,
        Ok(Outcome::Activated)
    );
    let stored = db.stored().await;
    // All or nothing: one world is already later than this.
    assert_eq!(
        db.push(&settings, &c, &[PRIMARY, SECOND], 150).await,
        Ok(Outcome::Superseded)
    );
    assert_eq!(db.stored().await, stored);
    assert_eq!(db.active().await, snapshot(&b));
    // Going back to an older build is a newer deployment of a retired snapshot.
    assert_eq!(
        db.push(&settings, &a, &[PRIMARY], 300).await,
        Ok(Outcome::Activated)
    );
    assert_eq!(db.active().await, snapshot(&a));

    let reader = CatalogStore::published_by_push(db.pool.clone(), settings.primary_scope().clone());
    let version: Uuid =
        sqlx::query_scalar("SELECT version_id FROM world_catalog_versions WHERE snapshot_id=$1")
            .bind(a.text("snapshot_id"))
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(reader.active_version_id().await, Ok(Some(version)));

    // A staff rollback to the retained snapshot, with the publication as its fence.
    let source = pinned_source(&db.pool).await.unwrap().unwrap();
    let earlier: Uuid =
        sqlx::query_scalar("SELECT version_id FROM world_catalog_versions WHERE snapshot_id=$1")
            .bind(b.text("snapshot_id"))
            .fetch_one(&db.pool)
            .await
            .unwrap();
    let target = CatalogStore::rollback_target(&db.pool, &source, earlier)
        .await
        .unwrap()
        .expect("retained snapshot is a rollback target");
    sqlx::query(
        "UPDATE world_catalog_publication
         SET snapshot_id=$1,rollback_selected=true,rollback_token=uuidv7() WHERE singleton",
    )
    .bind(&target.snapshot_id)
    .execute(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        db.push(&settings, &c, &[PRIMARY], 400).await,
        Ok(Outcome::Recorded)
    );
    assert_eq!(db.active().await, snapshot(&b));
    assert_eq!(reader.active_version_id().await, Ok(Some(earlier)));

    sqlx::query(
        "INSERT INTO admin_control_agents(agent_id,build,catalog_digest,advertised_operations,
             served_worlds,served_nodes,owner_epoch)
         VALUES('node',$1,decode(repeat('00',32),'hex'),'[]',ARRAY[$2],ARRAY[]::text[],1)",
    )
    .bind("c".repeat(40))
    .bind(PRIMARY)
    .execute(&db.pool)
    .await
    .unwrap();
    let statuses = world_statuses(&db.pool, &settings).await.unwrap();
    assert_eq!(
        statuses.iter().map(|row| row.world_id).collect::<Vec<_>>(),
        [id(PRIMARY), id(SECOND), id(OTHER)]
    );
    assert_eq!(statuses[0].published, Some("c".repeat(40)));
    assert_eq!(statuses[0].wiki, Some("b".repeat(40)));
    assert_eq!(statuses[0].build, Some("c".repeat(40)));
    assert_eq!(statuses[2].publisher_id.as_deref(), Some("two"));
    assert_eq!(statuses[2].build, None);
    // A recently replaced owner still has a fresh heartbeat.
    sqlx::query(
        "INSERT INTO admin_control_agents(agent_id,build,catalog_digest,advertised_operations,
        served_worlds,served_nodes,owner_epoch)
        SELECT 'replacement',$1,catalog_digest,advertised_operations,served_worlds,served_nodes,2
        FROM admin_control_agents WHERE agent_id='node'",
    )
    .bind("c".repeat(40))
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE admin_control_agents SET build=$1 WHERE agent_id='node'")
        .bind("b".repeat(40))
        .execute(&db.pool)
        .await
        .unwrap();
    let replaced = world_statuses(&db.pool, &settings).await.unwrap();
    assert_eq!(replaced[0].build, Some("c".repeat(40)));
    db.close().await;
}

#[tokio::test]
async fn an_unallocated_epoch_never_moves_the_wiki() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let mut values = values();
    values.insert(PUBLISHERS, publishers(UNALLOCATED_EPOCH).to_string());
    values.insert(ALLOW_UNALLOCATED, "true".into());
    let settings = load(&values).unwrap().unwrap();
    let mut source = catalog_fixture::supported_source();
    source["authority_epoch"] = UNALLOCATED_EPOCH.into();
    let artifact = catalog_fixture::emit(source);
    for _ in 0..2 {
        assert_eq!(
            db.push(&settings, &artifact, &[PRIMARY], 100).await,
            Ok(Outcome::Recorded)
        );
    }
    assert_eq!(db.active().await, None);
    assert_eq!(db.stored().await, (1, 1));
    db.close().await;
}

#[test]
fn the_testing_epoch_is_refused_in_production_and_unstated_environments() {
    let lookup = |selectors: [Option<&'static str>; 2]| {
        oteryn_core::restricted_environment(move |key| {
            let [platform, application] = selectors;
            match key {
                "OTERYN_ENV" => platform,
                _ => application,
            }
            .map(str::to_owned)
        })
    };
    for selectors in [
        [None, None],
        [Some("testing"), None],
        [None, Some("testing")],
        [Some("production"), Some("production")],
        [Some("production"), Some("testing")],
    ] {
        assert!(!crate::catalog::epoch_admitted(
            "testing-1",
            lookup(selectors)
        ));
    }
    for selectors in [
        [Some("testing"), Some("testing")],
        [Some("preprod"), Some("preproduction")],
    ] {
        assert!(crate::catalog::epoch_admitted(
            "testing-1",
            lookup(selectors)
        ));
    }
    assert!(crate::catalog::epoch_admitted("native-epoch-1", false));
}

fn testing_public_content(revision: char) -> Fixture {
    let mut source = catalog_fixture::supported_source();
    source["authority_epoch"] = "testing-1".into();
    source["source_revision"] = revision.to_string().repeat(40).into();
    source["content_profile_id"] = "oteryn:profile.public-content-view-v1".into();
    source["required_capabilities"] = json!(["spell", "town"]);
    let mut support = Vec::new();
    let mut completeness = Vec::new();
    for name in crate::catalog::CAPABILITIES {
        let present = matches!(name, "spell" | "town");
        support.push(
            json!({"capability_id":name,"support":if present {"supported"} else {"unsupported"}}),
        );
        completeness
            .push(json!({"capability_id":name,"state":if present {"complete"} else {"unknown"}}));
    }
    source["capability_manifest"] = support.into();
    source["completeness_manifest"] = completeness.into();
    source["entities"] = json!([
        {"type":"spell","capability_id":"spell","content_key":"oteryn:spell.light_healing",
         "data":{"payload_revision":1,"definition_revision":"definition-r1","name":"Light Healing",
           "carrier":"instant","words":"exura","vocations":["druid"],"level":8,"soul":0,
           "cooldown_ms":1000,"premium":false,"wheel_unlock":false,
           "groups":[{"group":"healing","cooldown_ms":1000}]}},
        {"type":"town","capability_id":"town","content_key":"oteryn:town.newhaven",
         "data":{"payload_revision":1,"definition_revision":"definition-r1","town_id":1,"name":"Newhaven"}}
    ]);
    catalog_fixture::emit(source)
}

#[test]
fn testing_public_content_verifies_towns_and_spells() {
    let artifact = testing_public_content('a');
    let source = pinned(&artifact);
    let mut provenance = Provenance {
        source_revision: &source.fence.source_revision,
        authority_epoch: &source.fence.authority_epoch,
        ruleset_id: &source.fence.ruleset_id,
        content_profile_id: &source.fence.content_profile_id,
        snapshot_id: None,
        non_production: true,
    };
    let verify = |scope: &Provenance<'_>| {
        verify_provenance(&artifact.bytes, artifact.sha256().as_bytes(), scope)
    };
    verify(&provenance).unwrap();
    provenance.non_production = false;
    assert_eq!(verify(&provenance).unwrap_err(), Error::ProvenanceConflict);
}

#[tokio::test]
async fn testing_public_content_projects_both_kinds_and_rechecks_retained_bytes() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let artifact = testing_public_content('a');
    let mut entries = publishers("testing-1");
    entries[0]["content_profile_id"] = artifact.text("content_profile_id").into();
    let mut config = values();
    config.insert(PUBLISHERS, entries.to_string());
    let settings = load(&config).unwrap().unwrap();
    let store = CatalogStore::published_by_push(db.pool.clone(), settings.primary_scope().clone());
    let app = router(db.pool.clone(), settings.clone()).unwrap();
    let declared = declared(&artifact, &[PRIMARY], 100);
    let (status, bytes) = call(
        &app,
        request(SAN, &declared, Body::from(artifact.bytes.clone())),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap()["result"],
        "activated"
    );
    let (version, kinds) = store.active_kinds().await.unwrap().unwrap();
    assert_eq!(kinds, ["Spell", "Town"]);
    let rows: Vec<String> =
        sqlx::query_scalar("SELECT kind FROM world_entities WHERE version_id=$1 ORDER BY kind")
            .bind(version)
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(rows, kinds);
    let expected = if crate::catalog::epoch_admitted_here("testing-1") {
        Ok(())
    } else {
        Err(Error::ProvenanceConflict)
    };
    assert_eq!(
        crate::catalog::refresh::read_source(&db.pool, &pinned(&artifact), true)
            .await
            .map(|_| ()),
        expected
    );
    let newer = testing_public_content('b');
    assert_eq!(
        db.push(&settings, &newer, &[PRIMARY], 101).await,
        Ok(Outcome::Activated)
    );
    let source = pinned_source(&db.pool).await.unwrap().unwrap();
    let target = CatalogStore::rollback_target(&db.pool, &source, version)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(target.snapshot_id, artifact.text("snapshot_id"));
    assert_eq!(
        CatalogStore::validate_retained(&db.pool, &target.snapshot_id).await,
        expected
    );
    db.close().await;
}

fn testing_epoch_artifact() -> Fixture {
    let mut source = catalog_fixture::supported_source();
    source["authority_epoch"] = "testing-1".into();
    catalog_fixture::emit(source)
}

fn pinned(artifact: &Fixture) -> Source {
    Source::local(
        PathBuf::from("test-only-unused-file"),
        Fence {
            source_revision: artifact.text("source_revision"),
            authority_epoch: artifact.text("authority_epoch"),
            ruleset_id: artifact.text("ruleset_id"),
            content_profile_id: artifact.text("content_profile_id"),
            snapshot_id: artifact.text("snapshot_id"),
        },
        artifact.sha256(),
    )
}

/// The push route activates the testing epoch. The pinned-source verification,
/// which refresh and staff rollback share, follows this process's environment.
#[tokio::test]
async fn the_testing_epoch_follows_the_environment_on_every_intake_path() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let admitted = crate::catalog::epoch_admitted_here("testing-1");
    let artifact = testing_epoch_artifact();
    let expected = if admitted {
        Ok(())
    } else {
        Err(Error::ProvenanceConflict)
    };
    let source = pinned(&artifact);
    let verified = crate::catalog::verify(&artifact.bytes, &artifact.sidecar, &source.fence);
    assert_eq!(verified.map(|_| ()), expected);

    let mut values = values();
    values.insert(PUBLISHERS, publishers("testing-1").to_string());
    let settings = load(&values).unwrap().unwrap();
    assert_eq!(
        db.push(&settings, &artifact, &[PRIMARY], 100).await,
        Ok(Outcome::Activated)
    );
    // Staff rollback re-verifies the retained bytes.
    assert_eq!(
        CatalogStore::validate_retained(&db.pool, &artifact.text("snapshot_id")).await,
        expected
    );
    db.close().await;
}

#[tokio::test]
async fn the_route_publishes_over_the_verified_identity() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let app = router(db.pool.clone(), settings()).unwrap();
    let artifact = fixture('a');
    for (sequence, expected) in [(100, "activated"), (100, "unchanged"), (99, "superseded")] {
        let declared = declared(&artifact, &[PRIMARY], sequence);
        let body = Body::from(artifact.bytes.clone());
        let (status, bytes) = call(&app, request(SAN, &declared, body)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            json!({"contract_version":1,"result":expected,
                   "snapshot_id":artifact.text("snapshot_id")})
        );
    }
    let other = fixture('b');
    let declared = declared(&other, &[PRIMARY], 100);
    let body = Body::from(other.bytes.clone());
    let (status, bytes) = call(&app, request(SAN, &declared, body)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(bytes.is_empty());
    db.close().await;
}

/// A body that never arrives; it reports that reading began.
struct Stalled(Option<oneshot::Sender<()>>);
impl HttpBody for Stalled {
    type Data = Bytes;
    type Error = Infallible;
    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<std::result::Result<hyper::body::Frame<Bytes>, Infallible>>> {
        if let Some(seen) = self.0.take() {
            let _ = seen.send(());
        }
        Poll::Pending
    }
}

fn assert_retry_later(response: &Response) {
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(response.headers().contains_key(header::RETRY_AFTER));
}

fn lazy_pool() -> PgPool {
    PgPoolOptions::new()
        .connect_lazy("postgres://localhost/unused")
        .unwrap()
}

/// Bytes that fail their digest, which is decided before any database query.
fn wrong_bytes(san: &str, world: &str, artifact: &Fixture) -> Request {
    request(san, &declared(artifact, &[world], 100), Body::from("x"))
}

#[tokio::test]
async fn each_publisher_reads_one_body_at_a_time() {
    let app = router(lazy_pool(), settings()).unwrap();
    let artifact = fixture('a');
    let (seen, reading) = oneshot::channel();
    let stalled = request(
        SAN,
        &declared(&artifact, &[PRIMARY], 100),
        Body::new(Stalled(Some(seen))),
    );
    let first = tokio::spawn(app.clone().oneshot(stalled));
    reading.await.unwrap();

    let (body, read) = watched(artifact.bytes.clone());
    let again = request(SAN, &declared(&artifact, &[PRIMARY], 100), body);
    assert_retry_later(&app.clone().oneshot(again).await.unwrap());
    assert!(!read.load(Ordering::SeqCst));
    // Another publisher is read and verified meanwhile.
    let other = wrong_bytes("game-two.test", OTHER, &artifact);
    assert_eq!(call(&app, other).await.0, StatusCode::BAD_REQUEST);

    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    let next = wrong_bytes(SAN, PRIMARY, &artifact);
    assert_eq!(call(&app, next).await.0, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_body_that_does_not_arrive_releases_its_publisher() {
    let app = router_with_body_deadline(lazy_pool(), settings(), Duration::from_millis(1)).unwrap();
    let artifact = fixture('a');
    let (seen, _reading) = oneshot::channel();
    let stalled = request(
        SAN,
        &declared(&artifact, &[PRIMARY], 100),
        Body::new(Stalled(Some(seen))),
    );
    assert_retry_later(&app.clone().oneshot(stalled).await.unwrap());
    let next = wrong_bytes(SAN, PRIMARY, &artifact);
    assert_eq!(call(&app, next).await.0, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_held_publication_lock_is_retried_later() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let app = router(db.pool.clone(), settings()).unwrap();
    let artifact = fixture('a');
    let push = || {
        let declared = declared(&artifact, &[PRIMARY], 100);
        request(SAN, &declared, Body::from(artifact.bytes.clone()))
    };
    let mut holder = db.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM world_catalog_publication WHERE singleton FOR UPDATE")
        .execute(&mut *holder)
        .await
        .unwrap();
    assert_retry_later(&app.clone().oneshot(push()).await.unwrap());
    holder.rollback().await.unwrap();
    assert_eq!(db.active().await, None);

    let (status, bytes) = call(&app, push()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap()["result"],
        "activated"
    );
    db.close().await;
}

#[tokio::test]
async fn a_recovered_snapshot_is_projected_by_the_next_push() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let settings = settings();
    let a = fixture('a');
    assert_eq!(
        db.push(&settings, &a, &[OTHER], 100).await,
        Ok(Outcome::Recorded)
    );
    // The recovery configures the snapshot and projects nothing.
    sqlx::query("SELECT world_catalog_recover_authority($1,$2,$3,$4,'evidence','plan')")
        .bind(Uuid::now_v7())
        .bind(a.text("snapshot_id"))
        .bind(a.text("ruleset_id"))
        .bind(a.text("content_profile_id"))
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(db.active().await, None);
    assert_eq!(
        db.push(&settings, &a, &[PRIMARY], 100).await,
        Ok(Outcome::Activated)
    );
    assert_eq!(db.active().await, Some(a.text("snapshot_id")));
    db.close().await;
}

#[tokio::test]
async fn a_retired_epoch_is_still_recorded_but_never_activated() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let settings = settings();
    let a = fixture('a');
    sqlx::query("INSERT INTO world_catalog_retired_epochs(authority_epoch) VALUES($1)")
        .bind(a.text("authority_epoch"))
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        db.push(&settings, &a, &[OTHER], 100).await,
        Ok(Outcome::Recorded)
    );
    assert_eq!(db.active().await, None);
    let stored = db.stored().await;
    assert_eq!(
        db.push(&settings, &a, &[PRIMARY], 100).await,
        Err(Error::ProvenanceConflict)
    );
    assert_eq!(db.stored().await, stored);
    db.close().await;
}

#[tokio::test]
async fn only_unused_older_candidates_are_dropped() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some(db) = Database::open().await else {
        return;
    };
    let settings = settings();
    let (wiki, second) = (fixture('a'), fixture('b'));
    db.push(&settings, &wiki, &[PRIMARY], 100).await.unwrap();
    db.push(&settings, &second, &[SECOND], 101).await.unwrap();
    let mut recorded = Vec::new();
    for (revision, sequence) in ['c', 'd', 'e', 'f', '0', '1', '2'].into_iter().zip(200..) {
        let artifact = fixture(revision);
        assert_eq!(
            db.push(&settings, &artifact, &[OTHER], sequence).await,
            Ok(Outcome::Recorded)
        );
        recorded.push(artifact.text("snapshot_id"));
    }
    let newest = usize::try_from(KEPT_CANDIDATES).unwrap();
    assert!(recorded.len() > newest);
    let mut kept = BTreeSet::from([wiki.text("snapshot_id"), second.text("snapshot_id")]);
    kept.extend(recorded.split_off(recorded.len() - newest));
    for table in ["world_catalog_candidates", "world_catalog_records"] {
        let found: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT DISTINCT snapshot_id FROM {table}"
        )))
        .fetch_all(&db.pool)
        .await
        .unwrap();
        assert_eq!(found.into_iter().collect::<BTreeSet<_>>(), kept, "{table}");
    }
    db.close().await;
}

#[tokio::test]
async fn primary_declaration_checks_epoch_after_staging() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    for rollback in [false, true] {
        let Some(db) = Database::open().await else {
            return;
        };
        let mut settings = settings();
        let a = fixture('a');
        if rollback {
            let earlier = fixture('b');
            assert_eq!(
                db.push(&settings, &earlier, &[PRIMARY], 10).await,
                Ok(Outcome::Activated)
            );
            assert_eq!(
                db.push(&settings, &fixture('c'), &[PRIMARY], 20).await,
                Ok(Outcome::Activated)
            );
            sqlx::query(
                "UPDATE world_catalog_publication
                 SET snapshot_id=$1,rollback_selected=true,rollback_token=uuidv7() WHERE singleton",
            )
            .bind(earlier.text("snapshot_id"))
            .execute(&db.pool)
            .await
            .unwrap();
        }
        // Commit retirement between the initial check and the publication lock.
        sqlx::raw_sql(
            "CREATE FUNCTION retire_staged_epoch() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
            INSERT INTO world_catalog_retired_epochs(authority_epoch) VALUES(NEW.authority_epoch);
            RETURN NEW;
        END; $$;
        CREATE TRIGGER retire_staged AFTER INSERT ON world_catalog_candidates
        FOR EACH ROW EXECUTE FUNCTION retire_staged_epoch()",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        settings.publication = rollback;
        assert_eq!(
            db.push(&settings, &a, &[PRIMARY], 100).await,
            Err(Error::ProvenanceConflict)
        );
        let sequence: Option<i64> =
            sqlx::query_scalar("SELECT sequence FROM world_content_deployments WHERE world_id=$1")
                .bind(id(PRIMARY))
                .fetch_optional(&db.pool)
                .await
                .unwrap();
        assert_eq!(sequence, rollback.then_some(20));
        db.close().await;
    }
}
