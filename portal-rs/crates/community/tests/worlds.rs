use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    response::Response,
};
use oteryn_community::worlds::{self, Config, runtime_status};
use oteryn_gameauth::runtime;
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgPoolOptions};
use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};
use tower::ServiceExt;
type TestResult = Result<(), Box<dyn std::error::Error>>;
const ID: &str = "0195ad31-14c0-7a12-8c51-3019a3d64509";
const CHANNEL: &str = "0195ad31-14c0-7a12-8c51-3019a3d64510";
const SECOND_CHANNEL: &str = "0195ad31-14c0-7a12-8c51-3019a3d64511";
const NODE: &str = "private-runtime.example";
const ROUTE: &str = "rt.1.12345678901234567890123456789012";
#[derive(Debug)]
struct Database {
    admin: PgPool,
    db: PgPool,
    schema: String,
}
impl Database {
    async fn new() -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("Skipping worlds DB test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(None);
        };
        static SEQUENCE: AtomicUsize = AtomicUsize::new(0);
        // Identifier consists solely of this static prefix and process-local integers.
        let schema = format!(
            "worlds_{}_{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        );
        let admin = PgPool::connect(&url).await?;
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let options = admin
            .connect_options()
            .as_ref()
            .clone()
            .options([("search_path", schema.as_str())]);
        let db = PgPoolOptions::new()
            .max_connections(2)
            .connect_with(options)
            .await?;
        oteryn_db::migrate(&db).await?;
        Ok(Some(Self { admin, db, schema }))
    }
    fn app(&self, enabled: bool, threshold: u64) -> Router {
        self.app_with_runtime(enabled, threshold, runtime::Settings::default())
    }
    fn app_with_runtime(
        &self,
        enabled: bool,
        threshold: u64,
        runtime: runtime::Settings,
    ) -> Router {
        // Mirrors the production composition, including the shared web surface.
        oteryn_web::router(
            oteryn_web::AppState {
                db: self.db.clone(),
            },
            "../../static",
        )
        .merge(worlds::router_with_status(
            self.db.clone(),
            Config {
                enabled,
                freshness_seconds: threshold,
            },
            runtime_status::source(self.db.clone(), runtime),
        ))
    }
    async fn registry(&self) -> TestResult {
        sqlx::query("INSERT INTO world_status(id,name,pvp_type,location) VALUES ($1::uuid,'Test <World>','Open PvP','Europe')").bind(ID).execute(&self.db).await?;
        Ok(())
    }
    async fn snapshot(&self, age: i64, payload: Value) -> TestResult {
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
        sqlx::query("UPDATE public_projection_state SET highest_epoch=1 WHERE id=1")
            .execute(&self.db)
            .await?;
        sqlx::query("INSERT INTO public_snapshots(family,subject,epoch,version,watermark,payload) VALUES ('world_online',$1,1,1,$2,$3) ON CONFLICT(family,subject,is_watermark) DO UPDATE SET watermark=EXCLUDED.watermark,payload=EXCLUDED.payload")
            .bind(ID).bind(now-age).bind(payload).execute(&self.db).await?;
        Ok(())
    }
    async fn channel(&self, channel: &str) -> TestResult {
        sqlx::query(
            "INSERT INTO game_channels (world_id,channel_id,native_route_host,native_route_port,
                native_route_tls_server_name,native_route_version,native_route_revision)
             VALUES ($1::uuid,$2::uuid,$3,7172,$3,1,$4)",
        )
        .bind(ID)
        .bind(channel)
        .bind(NODE)
        .bind(ROUTE)
        .execute(&self.db)
        .await?;
        Ok(())
    }
    async fn report(&self, channel: &str, ready: bool, age: i64) -> TestResult {
        sqlx::query(
            "INSERT INTO native_scope_assignments (world_id,channel_id,assignment_epoch,
                ownership_generation,node_identity,assigned_at)
             VALUES ($1::uuid,$2::uuid,1,1,$3,0) ON CONFLICT DO NOTHING",
        )
        .bind(ID)
        .bind(channel)
        .bind(NODE)
        .execute(&self.db)
        .await?;
        let content = json!({
            "source_authority": "oteryn-game",
            "world_id": ID,
            "channel_id": channel,
            "node_id": "0195ad31-14c0-7a12-8c51-3019a3d64512",
            "assignment_epoch": "1",
            "scope_ownership_generation": "1",
            "source_revision": "1",
            "decision_identity": "private-decision",
            "ready": ready,
            "published_at": "0",
            "protocol_major": 1,
            "transport_profile": 1,
            "route_revision": ROUTE,
            "runtime_observation_revision": "runtime.1",
            "ruleset_revision": "ruleset.1",
            "content_revision": "content.1",
            "map_revision": "map.1",
            "world_policy_revision": "policy.1",
            "offer_revision": "offer.1"
        });
        sqlx::query(
            "INSERT INTO native_runtime_status_reports (world_id,channel_id,assignment_epoch,
                scope_ownership_generation,source_revision,node_identity,content_json,observed_at)
             VALUES ($1::uuid,$2::uuid,1,1,1,$3,$4,
                floor(extract(epoch FROM clock_timestamp()))::bigint - $5)",
        )
        .bind(ID)
        .bind(channel)
        .bind(NODE)
        .bind(content.to_string())
        .bind(age)
        .execute(&self.db)
        .await?;
        Ok(())
    }
    async fn finish(self) -> TestResult {
        self.db.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema).await?;
        self.admin.close().await;
        Ok(())
    }
}
fn roster() -> Value {
    json!({"world_id": ID,"characters":[{"name":"Private roster name","vocation":1,"level":"10"}]})
}
async fn send(
    app: Router,
    uri: &str,
    etag: Option<&str>,
) -> Result<Response, Box<dyn std::error::Error>> {
    let mut request = Request::get(uri);
    if let Some(etag) = etag {
        request = request.header(header::IF_NONE_MATCH, etag);
    }
    Ok(app.oneshot(request.body(Body::empty())?).await?)
}
async fn body(response: Response) -> Result<String, Box<dyn std::error::Error>> {
    Ok(String::from_utf8(
        to_bytes(response.into_body(), 1_048_576).await?.to_vec(),
    )?)
}
async fn document(app: Router) -> Result<Value, Box<dyn std::error::Error>> {
    let response = send(app, "/api/v1/worlds", None).await?;
    assert_eq!(response.status(), StatusCode::OK);
    Ok(serde_json::from_str(&body(response).await?)?)
}

/// `observed` names the channel whose report is the oldest exposed observation.
async fn assert_runtime_status(
    app: Router,
    db: &Database,
    status: &str,
    label: &str,
    observed: Option<&str>,
) -> TestResult {
    let api = document(app.clone()).await?;
    let mut world = json!({"id":ID,"name":"Test <World>","status":status,"players_online":null});
    if let Some(channel) = observed {
        let observed_at: i64 = sqlx::query_scalar(
            "SELECT observed_at FROM native_runtime_status_reports WHERE channel_id=$1::uuid",
        )
        .bind(channel)
        .fetch_one(&db.db)
        .await?;
        let generated_at = api["generated_at"]
            .as_i64()
            .ok_or("missing generation time")?;
        world["observed_at"] = json!(observed_at);
        world["observation_age_seconds"] = json!(generated_at - observed_at);
    }
    assert_eq!(api["worlds"], json!([world]));
    let response = send(app, "/en/worlds", None).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = body(response).await?;
    assert!(html.contains(&format!(">{label}</span>")));
    assert!(!html.contains(NODE));
    assert!(!html.contains("private-decision"));
    assert!(!html.contains("Private roster name"));
    assert!(!html.contains("<dd>1</dd>"));
    assert_eq!(html.contains("<time "), observed.is_some());
    Ok(())
}

#[tokio::test]
async fn worlds_project_fenced_runtime_across_current_channels() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    let runtime = runtime::configured_settings(|key| match key {
        "GAME_AUTH_NATIVE_RUNTIME_STATUS_ENABLED" => Some("true".into()),
        "GAME_AUTH_NATIVE_RUNTIME_STATUS_FRESHNESS_SECONDS" => Some("60".into()),
        "GAME_AUTH_NATIVE_RUNTIME_STATUS_IDENTITIES" => Some(
            json!({NODE:[format!("{ID}/{CHANNEL}"),format!("{ID}/{SECOND_CHANNEL}")]}).to_string(),
        ),
        _ => None,
    });
    let app = |threshold| db.app_with_runtime(true, threshold, runtime.clone());
    db.registry().await?;
    db.snapshot(0, roster()).await?;
    db.channel(CHANNEL).await?;
    assert_runtime_status(app(30), &db, "unknown", "Unknown", None).await?;
    db.report(CHANNEL, true, 20).await?;
    assert_runtime_status(app(30), &db, "online", "Online", Some(CHANNEL)).await?;
    assert_runtime_status(app(10), &db, "stale", "Stale", Some(CHANNEL)).await?;
    assert_runtime_status(db.app(true, 30), &db, "unknown", "Unknown", None).await?;

    let response = send(app(30), "/api/v1/worlds", None).await?;
    let online_tag = response.headers()[header::ETAG].to_str()?.to_owned();
    let stale = send(app(10), "/api/v1/worlds", Some(&online_tag)).await?;
    assert_eq!(stale.status(), StatusCode::OK);
    assert_ne!(stale.headers()[header::ETAG], online_tag);

    sqlx::query("UPDATE game_channels SET native_route_revision='rt.2.replaced',native_route_version=2 WHERE channel_id=$1::uuid")
        .bind(CHANNEL)
        .execute(&db.db)
        .await?;
    assert_runtime_status(app(30), &db, "unknown", "Unknown", None).await?;
    sqlx::query("UPDATE game_channels SET native_route_revision=$2,native_route_version=1 WHERE channel_id=$1::uuid")
        .bind(CHANNEL)
        .bind(ROUTE)
        .execute(&db.db)
        .await?;

    db.channel(SECOND_CHANNEL).await?;
    assert_runtime_status(app(30), &db, "degraded", "Degraded", Some(CHANNEL)).await?;
    db.report(SECOND_CHANNEL, false, 0).await?;
    assert_runtime_status(app(30), &db, "degraded", "Degraded", Some(CHANNEL)).await?;
    // A fresh negative readiness signal is useful on its own, but it cannot
    // establish a World-wide outage.
    assert_runtime_status(app(10), &db, "degraded", "Degraded", Some(CHANNEL)).await?;
    sqlx::query("DELETE FROM game_channels WHERE channel_id=$1::uuid")
        .bind(SECOND_CHANNEL)
        .execute(&db.db)
        .await?;
    assert_runtime_status(app(30), &db, "online", "Online", Some(CHANNEL)).await?;

    sqlx::query("UPDATE native_scope_assignments SET assignment_epoch=2 WHERE channel_id=$1::uuid")
        .bind(SECOND_CHANNEL)
        .execute(&db.db)
        .await?;
    assert_runtime_status(app(30), &db, "unknown", "Unknown", None).await?;
    db.finish().await
}

#[tokio::test]
async fn worlds_seeded_page_and_minimal_versioned_api() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    db.registry().await?;
    db.snapshot(0, roster()).await?;
    let response = send(db.app(true, 120), "/api/v1/worlds", None).await?;
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    let raw = body(response).await?;
    assert!(!raw.contains("Private roster name"));
    let api: Value = serde_json::from_str(&raw)?;
    assert_eq!(api.as_object().map(|v| v.len()), Some(3));
    assert_eq!(api["schema"], 1);
    assert!(api["generated_at"].is_u64());
    assert_eq!(
        api["worlds"],
        json!([{"id":ID,"name":"Test <World>","status":"unknown","players_online":null}])
    );
    for (uri, lang, title) in [
        ("/en/worlds", "en", "World status"),
        ("/pl/worlds", "pl", "Status światów"),
        ("/worlds", "pl", "Status światów"),
    ] {
        let response = send(db.app(true, 120), uri, None).await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_LANGUAGE], lang);
        let html = body(response).await?;
        for text in [
            title,
            "Test &#60;World&#62;",
            "Open PvP",
            "Europe",
            "UTC",
            if lang == "en" { "Unknown" } else { "Nieznany" },
            "op-badge--warning",
            "name=\"viewport\"",
            "href=\"#main\"",
        ] {
            assert!(html.contains(text), "missing {text}");
        }
        assert!(!html.contains("Private roster name"));
        assert!(!html.contains("<World>"));
        assert!(!html.contains("<header"));
        assert!(html.contains("<nav aria-label="));
        let footer = html.find("<footer").ok_or("missing worlds footer")?;
        let main_end = html.find("</main>").ok_or("missing worlds main")?;
        assert!(footer < main_end);
    }
    db.finish().await
}
#[tokio::test]
async fn worlds_missing_stale_future_and_old_epoch_are_unknown() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    db.registry().await?;
    let api = document(db.app(true, 120)).await?;
    assert_eq!(api["worlds"][0]["players_online"], Value::Null);
    for age in [121, -60] {
        db.snapshot(age, roster()).await?;
        let api = document(db.app(true, 120)).await?;
        assert_eq!(api["worlds"][0]["status"], "unknown");
        assert!(api["worlds"][0]["players_online"].is_null());
        let html = body(send(db.app(true, 120), "/en/worlds", None).await?).await?;
        assert!(html.contains("Unknown"));
        assert!(html.contains("op-badge--warning"));
        assert!(!html.contains("<dd>0</dd>"));
    }
    db.snapshot(60, roster()).await?;
    assert_eq!(
        document(db.app(true, 120)).await?["worlds"][0]["status"],
        "unknown"
    );
    assert_eq!(
        document(db.app(true, 30)).await?["worlds"][0]["status"],
        "unknown"
    );
    sqlx::query("UPDATE public_projection_state SET highest_epoch=2 WHERE id=1")
        .execute(&db.db)
        .await?;
    assert_eq!(
        document(db.app(true, 120)).await?["worlds"][0]["status"],
        "unknown"
    );
    db.finish().await
}
#[tokio::test]
async fn worlds_etag_revalidates_and_changes_with_public_data() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    db.registry().await?;
    db.snapshot(0, roster()).await?;
    let first = send(db.app(true, 120), "/api/v1/worlds", None).await?;
    let tag = first.headers()[header::ETAG].to_str()?.to_owned();
    for conditional in [
        tag.clone(),
        format!("\"other\", {}", &tag[2..]),
        "*".to_owned(),
    ] {
        let response = send(db.app(true, 120), "/api/v1/worlds", Some(&conditional)).await?;
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(response.headers()[header::ETAG], tag);
        assert!(body(response).await?.is_empty());
    }
    for (age, payload) in [(121, roster()), (0, json!({"world_id":ID,"characters":[]}))] {
        db.snapshot(age, payload).await?;
        let response = send(db.app(true, 120), "/api/v1/worlds", Some(&tag)).await?;
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(response.headers()[header::ETAG], tag);
    }
    sqlx::query("UPDATE world_status SET name='Renamed registry world'")
        .execute(&db.db)
        .await?;
    let response = send(db.app(true, 120), "/api/v1/worlds", Some(&tag)).await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_ne!(response.headers()[header::ETAG], tag);
    db.finish().await
}
#[tokio::test]
async fn worlds_flag_off_is_404_even_with_seeded_data() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    db.registry().await?;
    db.snapshot(0, roster()).await?;
    for uri in ["/worlds", "/en/worlds", "/pl/worlds", "/api/v1/worlds"] {
        assert_eq!(
            send(db.app(false, 120), uri, Some("*")).await?.status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            send(db.app(true, 0), uri, None).await?.status(),
            StatusCode::NOT_FOUND
        );
    }
    assert!(!Config::default().enabled);
    db.finish().await
}
#[tokio::test]
async fn worlds_empty_registry_and_zero_players_are_distinct() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    db.snapshot(0, roster()).await?; // A projection cannot invent a registry entry.
    assert_eq!(document(db.app(true, 120)).await?["worlds"], json!([]));
    let html = body(send(db.app(true, 120), "/en/worlds", None).await?).await?;
    assert!(html.contains("No worlds available"));
    assert!(html.contains("op-empty"));
    db.registry().await?;
    db.snapshot(0, json!({"world_id":ID,"characters":[]}))
        .await?;
    let api = document(db.app(true, 120)).await?;
    assert_eq!(api["worlds"][0]["players_online"], Value::Null);
    assert_eq!(api["worlds"][0]["status"], "unknown");
    db.finish().await
}
#[tokio::test]
async fn worlds_bad_registry_input_and_malformed_observations_fail_closed() -> TestResult {
    let Some(db) = Database::new().await? else {
        return Ok(());
    };
    for id in ["not-a-uuid", "00000000-0000-0000-0000-000000000000"] {
        assert!(
            sqlx::query("INSERT INTO world_status(id,name) VALUES($1::uuid,'Bad')")
                .bind(id)
                .execute(&db.db)
                .await
                .is_err()
        );
    }
    db.registry().await?;
    for payload in [
        json!({"world_id":ID,"characters":{}}),
        json!({"world_id":"other","characters":[]}),
        json!({}),
    ] {
        db.snapshot(0, payload).await?;
        let api = document(db.app(true, 120)).await?;
        assert_eq!(api["worlds"][0]["status"], "unknown");
        assert!(api["worlds"][0]["players_online"].is_null());
    }
    db.finish().await
}

#[tokio::test]
async fn audit06_world_catalogue_overflow_is_unavailable() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    sqlx::query("INSERT INTO world_status(id,name) SELECT uuidv7(),'World '||i FROM generate_series(1,10000) i").execute(&db.db).await?;
    assert_eq!(
        send(db.app(true, 120), "/api/v1/worlds", None)
            .await?
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        send(db.app(true, 120), "/en/worlds", None).await?.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    db.finish().await
}

#[tokio::test]
async fn audit06_world_database_wait_rechecks_serving_clock() -> TestResult {
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    db.registry().await?;
    db.snapshot(0, roster()).await?;
    let mut lock = db.db.begin().await?;
    sqlx::query("LOCK TABLE public_snapshots IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await?;
    let app = db.app(true, 1);
    let read = tokio::spawn(async move {
        send(app, "/api/v1/worlds", None)
            .await
            .map_err(|e| e.to_string())
    });
    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
    lock.commit().await?;
    let response = read.await?.map_err(|_| "world request failed")?;
    let v: Value = serde_json::from_str(&body(response).await?)?;
    assert_eq!(v["worlds"][0]["status"], "unknown");
    assert!(v["worlds"][0]["players_online"].is_null());
    db.finish().await
}

#[tokio::test]
async fn audit_w2_c04_c07_presence_never_authorizes_runtime_or_cached_claims() -> TestResult {
    let started = std::time::Instant::now();
    let db = Database::new().await?.ok_or("PostgreSQL required")?;
    db.registry().await?;
    db.snapshot(119, roster()).await?;
    let response = send(db.app(true, 120), "/api/v1/worlds", None).await?;
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let tag = response.headers()[header::ETAG].to_str()?.to_owned();
    let document: Value = serde_json::from_str(&body(response).await?)?;
    assert_eq!(document["worlds"][0]["status"], "unknown");
    assert!(document["worlds"][0]["players_online"].is_null());
    let response = send(db.app(true, 120), "/api/v1/worlds", Some(&tag)).await?;
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let page = body(send(db.app(true, 120), "/en/worlds", None).await?).await?;
    assert!(page.contains("Unknown"));
    assert!(!page.contains("<dd>1</dd>"));
    db.finish().await?;
    eprintln!(
        "audit_w2_c04_c07_presence_never_authorizes_runtime_or_cached_claims {:?}",
        started.elapsed()
    );
    Ok(())
}
