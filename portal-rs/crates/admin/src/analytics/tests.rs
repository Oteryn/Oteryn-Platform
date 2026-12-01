#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use serde_json::Value;
use sqlx::{AssertSqlSafe, PgPool, postgres::PgPoolOptions};
use tower::ServiceExt;
use uuid::Uuid;
const NOW: u64 = 1794000000;
const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/admin_analytics"
);
fn page() -> wire::Page {
    serde_json::from_slice(
        &std::fs::read(format!("{FIXTURE}/valid/page-creature_kills_daily.json")).unwrap(),
    )
    .unwrap()
}
#[test]
fn byte_exact_consumer_goldens() {
    for (directory, valid) in [("valid", true), ("invalid", false)] {
        for path in std::fs::read_dir(format!("{FIXTURE}/{directory}")).unwrap() {
            let path = path.unwrap().path();
            let name = path.file_name().unwrap().to_str().unwrap();
            let op = if name.starts_with("page") {
                "page"
            } else if name.starts_with("commit") {
                "commit"
            } else {
                "watermark"
            };
            let result = wire::parse(op, &std::fs::read(&path).unwrap(), NOW);
            assert_eq!(result.is_ok(), valid, "{name}: {result:?}");
        }
    }
}
#[test]
fn uint64_and_activity_arithmetic_boundaries() {
    assert_eq!(wire::uint("18446744073709551615").unwrap(), u64::MAX);
    let mut p = page();
    p.family = wire::Family::WorldActivityHourly;
    p.bucket_end = (1793664000u64 + 3600).to_string();
    p.rows[0].key = "world".into();
    for values in [["1", "3600", "1", "1000"], ["0", "0", "0", "0"]] {
        p.rows[0].values = values.map(str::to_owned).to_vec();
        assert!(wire::parse("page", &serde_json::to_vec(&p).unwrap(), NOW).is_ok());
    }
    for values in [
        ["1", "3600", "0", "1000"],
        ["1", "3600", "1", "999"],
        ["1", "18446744073709551615", "1", "0"],
    ] {
        p.rows[0].values = values.map(str::to_owned).to_vec();
        assert!(wire::parse("page", &serde_json::to_vec(&p).unwrap(), NOW).is_err());
    }
}
#[tokio::test]
async fn analytics_startup_ignores_stale_ingest_settings_only_when_ingest_is_disabled() {
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://unused@127.0.0.1:1/unused")
        .unwrap();
    let mut startup_errors = Vec::new();
    for (setting, stale) in [
        ("OTERYN_ADMIN_ANALYTICS_RATE", "not-a-rate"),
        ("OTERYN_ADMIN_ANALYTICS_RATE", "0"),
        ("OTERYN_ADMIN_ANALYTICS_STAGING_BYTES", "not-a-limit"),
        ("OTERYN_ADMIN_ANALYTICS_STAGING_BYTES", "8388607"),
        ("OTERYN_ADMIN_ANALYTICS_PEER_SAN", "retired-peer"),
    ] {
        for (ingest, present) in [(false, false), (true, false), (false, true), (true, true)] {
            let result = router_from_lookup(pool.clone(), &|key| {
                match key {
                    key if key == setting => Some(stale),
                    "OTERYN_ADMIN_ANALYTICS_INGEST" => Some(if ingest { "true" } else { "false" }),
                    "OTERYN_ADMIN_ANALYTICS_PRESENT" => {
                        Some(if present { "true" } else { "false" })
                    }
                    "OTERYN_ADMIN_ANALYTICS_AUTHORITY" => Some("test-game"),
                    "OTERYN_ADMIN_ANALYTICS_PRIVACY" => Some("policy-1"),
                    _ => None,
                }
                .map(str::to_owned)
            });
            if ingest {
                assert!(result.is_err(), "accepted {setting}={stale} while enabled");
                continue;
            }
            let app = match result {
                Ok(app) => app,
                Err(error) => {
                    startup_errors.push(format!("{setting}={stale} (present={present}): {error}"));
                    continue;
                }
            };
            for operation in ["page", "commit", "watermark"] {
                let mut request =
                    Request::post(format!("/internal/v1/admin-analytics/{operation}"))
                        .body(Body::empty())
                        .unwrap();
                request
                    .extensions_mut()
                    .insert(guard::VerifiedClient::from_verified_tls13_http11(
                        guard::Identity::san("game-admin-analytics").unwrap(),
                    ));
                assert_eq!(
                    app.clone().oneshot(request).await.unwrap().status(),
                    StatusCode::SERVICE_UNAVAILABLE
                );
            }
            if !present {
                assert_eq!(
                    get(app, "/admin/analytics").await.status(),
                    StatusCode::NOT_FOUND
                );
            }
        }
    }
    assert!(
        startup_errors.is_empty(),
        "startup refused with ingest disabled: {startup_errors:?}"
    );
}

#[tokio::test]
async fn analytics_presentation_only_requires_authority_and_privacy() {
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://unused@127.0.0.1:1/unused")
        .unwrap();
    for missing in [
        "OTERYN_ADMIN_ANALYTICS_AUTHORITY",
        "OTERYN_ADMIN_ANALYTICS_PRIVACY",
    ] {
        let result = router_from_lookup(pool.clone(), &|key| {
            match key {
                key if key == missing => None,
                "OTERYN_ADMIN_ANALYTICS_PRESENT" => Some("true"),
                "OTERYN_ADMIN_ANALYTICS_AUTHORITY" => Some("test-game"),
                "OTERYN_ADMIN_ANALYTICS_PRIVACY" => Some("policy-1"),
                _ => None,
            }
            .map(str::to_owned)
        });
        assert!(result.is_err(), "presentation started without {missing}");
    }
}

#[tokio::test]
async fn analytics_startup_accepts_valid_ingest_configuration_and_checks_peer() {
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://unused@127.0.0.1:1/unused")
        .unwrap();
    let app = router_from_lookup(pool, &|key| {
        match key {
            "OTERYN_ADMIN_ANALYTICS_INGEST" => Some("true"),
            "OTERYN_ADMIN_ANALYTICS_AUTHORITY" => Some("test-game"),
            "OTERYN_ADMIN_ANALYTICS_PRIVACY" => Some("policy-1"),
            "OTERYN_ADMIN_ANALYTICS_PEER_SAN" => Some("game-admin-analytics"),
            _ => None,
        }
        .map(str::to_owned)
    })
    .unwrap();
    for (peer, probe, status) in [
        ("retired-peer", false, StatusCode::UNAUTHORIZED),
        ("game-admin-analytics", true, StatusCode::NO_CONTENT),
        ("game-admin-analytics", false, StatusCode::BAD_REQUEST),
    ] {
        let mut request = Request::post("/internal/v1/admin-analytics/page")
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap();
        request
            .extensions_mut()
            .insert(guard::VerifiedClient::from_verified_tls13_http11(
                guard::Identity::san(peer).unwrap(),
            ));
        if probe {
            request.extensions_mut().insert(guard::PeerAdmissionProbe);
        }
        assert_eq!(app.clone().oneshot(request).await.unwrap().status(), status);
    }
}

#[tokio::test]
async fn wrong_purpose_transport_and_bounds() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://unused@127.0.0.1:1/unused")
        .unwrap();
    let identities = Arc::new(
        guard::IdentityMap::new(vec![
            guard::Binding {
                identity: guard::Identity::san("analytics-test").unwrap(),
                group: "game-admin-analytics".into(),
            },
            guard::Binding {
                identity: guard::Identity::san("public-test").unwrap(),
                group: "public-projection".into(),
            },
            guard::Binding {
                identity: guard::Identity::san("control-test").unwrap(),
                group: "admin-control".into(),
            },
        ])
        .unwrap(),
    );
    let app = router(
        pool,
        Config {
            ingest: true,
            requests_per_minute: 1200,
            ..Config::default()
        },
        identities,
    );
    for peer in [None, Some("public-test"), Some("control-test")] {
        let mut request = Request::post("/internal/v1/admin-analytics/page")
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap();
        if let Some(peer) = peer {
            request
                .extensions_mut()
                .insert(guard::VerifiedClient::from_verified_tls13_http11(
                    guard::Identity::san(peer).unwrap(),
                ));
        }
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(
            to_bytes(response.into_body(), 256)
                .await
                .unwrap()
                .is_empty()
        );
    }
    for (body, length) in [
        ("{}".to_owned(), "01"),
        ("x".repeat(131073), "131073"),
        ("{}".into(), "3"),
    ] {
        let mut request = Request::post("/internal/v1/admin-analytics/page")
            .header("content-type", "application/json")
            .header("content-length", length)
            .body(Body::from(body))
            .unwrap();
        request
            .extensions_mut()
            .insert(guard::VerifiedClient::from_verified_tls13_http11(
                guard::Identity::san("analytics-test").unwrap(),
            ));
        assert_eq!(
            app.clone().oneshot(request).await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );
    }
}
async fn database() -> Option<(PgPool, PgPool, String)> {
    database_at(i64::MAX).await
}

async fn database_at(version: i64) -> Option<(PgPool, PgPool, String)> {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL").ok()?;
    let root = PgPool::connect(&url).await.unwrap();
    let name = format!("analytics_test_{}", Uuid::now_v7().simple());
    sqlx::query(AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&root)
        .await
        .unwrap();
    let options: sqlx::postgres::PgConnectOptions = url.parse().unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect_with(options.database(&name))
        .await
        .unwrap();
    for migration in oteryn_db::MIGRATOR
        .iter()
        .take_while(|migration| migration.version <= version)
    {
        if migration.migration_type.is_down_migration() {
            continue;
        }
        sqlx::raw_sql(AssertSqlSafe(migration.sql.as_ref()))
            .execute(&pool)
            .await
            .unwrap();
    }
    Some((pool, root, name))
}
async fn clean(pool: PgPool, root: PgPool, name: String) {
    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP DATABASE {name} WITH (FORCE)")))
        .execute(&root)
        .await
        .unwrap();
    root.close().await;
}
async fn store(pool: PgPool) -> store::Store {
    sqlx::query("INSERT INTO admin_analytics.fence(authority,epoch,privacy_floor) VALUES('test-game',1,'policy-1')").execute(&pool).await.unwrap();
    store::Store {
        pool,
        authority: "test-game".into(),
        privacy: "policy-1".into(),
        rate: 1200,
        max_staging_bytes: 268435456,
    }
}
async fn publish(store: &store::Store, p: &wire::Page) -> Result<&'static str, store::Error> {
    let raw = serde_json::to_vec(p).unwrap();
    store
        .ingest(wire::parse("page", &raw, NOW).unwrap(), &raw, NOW)
        .await
}
fn commit(p: &wire::Page) -> wire::Commit {
    wire::Commit {
        contract_version: 1,
        operation: "CommitAdminAnalyticsSnapshotV1".into(),
        source_authority: p.source_authority.clone(),
        family: p.family,
        world_id: p.world_id.clone(),
        bucket_start: p.bucket_start.clone(),
        bucket_end: p.bucket_end.clone(),
        analytics_epoch: p.analytics_epoch.clone(),
        snapshot_revision: p.snapshot_revision.clone(),
        source_observed_at: p.source_observed_at.clone(),
        privacy_policy_revision: p.privacy_policy_revision.clone(),
        state: "replace".into(),
        row_count: p.rows.len().to_string(),
        page_digests: vec![store::digest(&serde_json::to_vec(p).unwrap())],
    }
}
async fn apply(store: &store::Store, c: &wire::Commit) -> Result<&'static str, store::Error> {
    let raw = serde_json::to_vec(c).unwrap();
    store
        .ingest(wire::parse("commit", &raw, NOW).unwrap(), &raw, NOW)
        .await
}
#[tokio::test]
async fn postgres_retries_conflicts_revisions_pages_and_fence() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some((pool, root, name)) = database().await else {
        eprintln!("PORTAL_TEST_DATABASE_URL unset");
        return;
    };
    let s = store(pool.clone()).await;
    let mut p = page();
    assert_eq!(publish(&s, &p).await.unwrap(), "accepted");
    assert_eq!(publish(&s, &p).await.unwrap(), "accepted");
    let c = commit(&p);
    assert_eq!(apply(&s, &c).await.unwrap(), "accepted");
    // Equal retry models a lost acknowledgement after the durable commit.
    assert_eq!(apply(&s, &c).await.unwrap(), "accepted");
    p.snapshot_revision = "3".into();
    p.rows[0].state = "incomplete".into();
    p.rows[0].values.clear();
    publish(&s, &p).await.unwrap();
    apply(&s, &commit(&p)).await.unwrap();
    let state: String = sqlx::query_scalar("SELECT state FROM admin_analytics.rows")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(state, "incomplete");
    p.snapshot_revision = "2".into();
    assert_eq!(publish(&s, &p).await.unwrap(), "superseded");
    assert_eq!(apply(&s, &commit(&p)).await.unwrap(), "superseded");
    p.snapshot_revision = "4".into();
    p.page_count = "2".into();
    publish(&s, &p).await.unwrap();
    let mut c = commit(&p);
    c.page_digests.push("a".repeat(64));
    c.row_count = "2".into();
    assert!(matches!(
        apply(&s, &c).await,
        Err(store::Error::Unavailable)
    ));
    let mut second = p.clone();
    second.page_index = "1".into();
    second.source_observed_at = "1793836801".into();
    second.rows[0].key = "z".into();
    publish(&s, &second).await.unwrap();
    c.page_digests[1] = store::digest(&serde_json::to_vec(&second).unwrap());
    assert!(matches!(apply(&s, &c).await, Err(store::Error::Invalid)));
    second.source_observed_at = p.source_observed_at.clone();
    assert!(matches!(
        publish(&s, &second).await,
        Err(store::Error::Conflict)
    ));
    let mut conflict = commit(&page());
    conflict.state = "erase".into();
    conflict.row_count = "0".into();
    conflict.page_digests.clear();
    assert!(matches!(
        apply(&s, &conflict).await,
        Err(store::Error::Conflict)
    ));
    p.analytics_epoch = "2".into();
    p.snapshot_revision = "1".into();
    p.page_count = "1".into();
    publish(&s, &p).await.unwrap();
    assert_eq!(publish(&s, &page()).await.unwrap(), "superseded");
    let mut altered = page();
    altered.rows[0].values[0] = "1".into();
    assert!(matches!(
        publish(&s, &altered).await,
        Err(store::Error::Conflict)
    ));
    assert!(matches!(
        apply(&s, &commit(&altered)).await,
        Err(store::Error::Conflict)
    ));
    let mut unknown_policy = p.clone();
    unknown_policy.analytics_epoch = "3".into();
    unknown_policy.privacy_policy_revision = "unknown-policy".into();
    assert!(matches!(
        publish(&s, &unknown_policy).await,
        Err(store::Error::Unavailable)
    ));

    sqlx::raw_sql("DELETE FROM admin_analytics.rows; DELETE FROM admin_analytics.subjects; DELETE FROM admin_analytics.generations").execute(&pool).await.unwrap();
    let epoch: String = sqlx::query_scalar("SELECT epoch::text FROM admin_analytics.fence")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(epoch, "2");
    clean(pool, root, name).await;
}

#[derive(Clone)]
struct Identity(Option<crate::web::StaffIdentity>);
impl crate::web::StaffSession for Identity {
    async fn resolve(
        &self,
        _: &oteryn_web::session::BrowserSession,
    ) -> Option<crate::web::StaffIdentity> {
        self.0
    }
}
impl crate::rbac::AccountStateReader for Identity {
    // Synthetic session authority for this fixture; production denies missing proofs.
    async fn authenticated_in(
        &self,
        connection: &mut sqlx::PgConnection,
        context: oteryn_admin::rbac::CheckContext,
    ) -> std::result::Result<bool, oteryn_admin::rbac::AccountStateUnavailable> {
        if let Some(proof) = context.session_proof {
            oteryn_admin::rbac::durable_session_in(connection, context.account, proof).await
        } else {
            Ok(!context.require_staff_mfa || context.mfa_verified)
        }
    }

    async fn state(
        &self,
        _: Uuid,
    ) -> Result<crate::rbac::AccountState, crate::rbac::AccountStateUnavailable> {
        Ok(crate::rbac::AccountState::Active)
    }
}
fn panel(pool: PgPool, actor: Option<crate::web::StaffIdentity>, present: bool) -> Router {
    web::router(
        pool,
        Config {
            present,
            authority: "test-game".into(),
            privacy: "policy-1".into(),
            ..Config::default()
        },
        crate::web::PanelConfig {
            admin_panel: true,
            host: "staff.test".into(),
        },
        Identity(actor),
        Identity(actor),
    )
}
async fn get(app: Router, path: &str) -> axum::response::Response {
    app.oneshot(
        Request::get(path)
            .header("host", "staff.test")
            .header("accept-language", "en")
            .body(Body::empty())
            .unwrap(),
    )
    .await
    .unwrap()
}
async fn staff(pool: &PgPool, role: &str) -> crate::web::StaffIdentity {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key=$2",
    )
    .bind(id)
    .bind(role)
    .execute(pool)
    .await
    .unwrap();
    crate::web::StaffIdentity {
        account: id,
        mfa_satisfied: true,
    }
}

async fn browser_staff(pool: &PgPool, role: &str) -> (Uuid, String) {
    use sha2::{Digest, Sha256};

    let actor = staff(pool, role).await.account;
    let session = format!("{:x}", Sha256::digest(Uuid::now_v7().as_bytes()));
    let grant = format!("{:x}", Sha256::digest(Uuid::now_v7().as_bytes()));
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'unused','active','en',now())")
        .bind(actor).bind(format!("{actor}@local.test")).execute(pool).await.unwrap();
    sqlx::query("WITH totp AS (
        INSERT INTO account_mfa_totp(account_id,secret,confirmed) VALUES($1,$2,true) RETURNING generation
    ) INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at)
      SELECT $3,$1,generation,$4,'grant',now()+interval '1 hour' FROM totp")
        .bind(actor).bind([1_u8; 32].as_slice()).bind(Sha256::digest(&grant).to_vec())
        .bind(Sha256::digest(b"unused").to_vec()).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,user_agent_summary,idle_expires_at,absolute_expires_at,data,csrf_token,authorization_generation)
       SELECT $1,id,'staff-test',now()+interval '1 hour',now()+interval '1 day',jsonb_build_object('mfa_grant',$2::text),$3,native_security_generation FROM accounts WHERE id=$4")
        .bind(Sha256::digest(&session).to_vec()).bind(grant)
        .bind(format!("{:x}", Sha256::digest(Uuid::now_v7().as_bytes()))).bind(actor)
        .execute(pool).await.unwrap();
    (actor, format!("__Host-oteryn_session={session}"))
}

#[tokio::test]
async fn postgres_presentation_only_reads_existing_analytics_with_stale_ingest_settings() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some((pool, root, name)) = database().await else {
        eprintln!("PORTAL_TEST_DATABASE_URL unset");
        return;
    };
    let store = store(pool.clone()).await;
    let current = now();
    let end = (current / 86400 - 2) * 86400;
    let mut p = page();
    p.bucket_start = (end - 86400).to_string();
    p.bucket_end = end.to_string();
    p.source_observed_at = (end + 86400).to_string();
    let raw = serde_json::to_vec(&p).unwrap();
    store
        .ingest(wire::parse("page", &raw, current).unwrap(), &raw, current)
        .await
        .unwrap();
    let raw = serde_json::to_vec(&commit(&p)).unwrap();
    store
        .ingest(wire::parse("commit", &raw, current).unwrap(), &raw, current)
        .await
        .unwrap();
    accept_test_baseline(&pool).await;
    let mut w: wire::Watermark =
        serde_json::from_slice(&std::fs::read(format!("{FIXTURE}/valid/watermark.json")).unwrap())
            .unwrap();
    w.observed_at = current.to_string();
    w.complete_through = current.to_string();
    let raw = serde_json::to_vec(&w).unwrap();
    store
        .ingest(
            wire::parse("watermark", &raw, current).unwrap(),
            &raw,
            current,
        )
        .await
        .unwrap();
    let query = format!(
        "?world={}&start={}&end={}",
        p.world_id, p.bucket_start, p.bucket_end
    );

    // Model data left by the previous process and wait for the new router's
    // first maintenance run before requesting reads that share its lock.
    p.snapshot_revision = "2".into();
    let raw = serde_json::to_vec(&p).unwrap();
    store
        .ingest(wire::parse("page", &raw, current).unwrap(), &raw, current)
        .await
        .unwrap();
    assert_eq!(
        sqlx::query(
            "UPDATE admin_analytics.pages SET staged_at=now()-interval '25 hours' WHERE revision=2"
        )
        .execute(&pool)
        .await
        .unwrap()
        .rows_affected(),
        1
    );

    let (admin, admin_cookie) = browser_staff(&pool, "platform_admin").await;
    let (support, support_cookie) = browser_staff(&pool, "support").await;
    let configured = |present| {
        router_from_lookup(pool.clone(), &|key| match key {
            "OTERYN_ADMIN_PANEL" => Some("true".into()),
            "OTERYN_ADMIN_HOST" => Some("staff.test".into()),
            "OTERYN_MFA_KEY" => Some("12".repeat(32)),
            "OTERYN_ADMIN_ANALYTICS_PRESENT" if present => Some("true".into()),
            "OTERYN_ADMIN_ANALYTICS_AUTHORITY" => Some("test-game".into()),
            "OTERYN_ADMIN_ANALYTICS_PRIVACY" => Some("policy-1".into()),
            "OTERYN_ADMIN_ANALYTICS_RATE" => Some("0".into()),
            "OTERYN_ADMIN_ANALYTICS_STAGING_BYTES" => Some("8388607".into()),
            "OTERYN_ADMIN_ANALYTICS_PEER_SAN" => Some("retired-peer".into()),
            _ => None,
        })
    };
    let result = configured(true);
    let app = match result {
        Ok(app) => app,
        Err(error) => {
            clean(pool, root, name).await;
            panic!("presentation-only startup failed: {error}");
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM admin_analytics.pages WHERE revision=2)",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("startup maintenance purges staged pages with ingest off");

    let request = |path: &str, lang: &str, cookie: &str| {
        Request::get(path)
            .header("host", "staff.test")
            .header("accept-language", lang)
            .header("cookie", cookie)
            .body(Body::empty())
            .unwrap()
    };
    let views = [
        ("", ""),
        ("/creatures", query.as_str()),
        ("/activity", ""),
        ("/levels", ""),
        ("/health", ""),
        ("/economy", ""),
    ];
    for lang in ["pl", "en"] {
        for (suffix, filter) in views {
            for extension in ["", "/data"] {
                let target = format!("/admin/analytics{suffix}{extension}");
                let url = format!("{target}{filter}");
                let response = app
                    .clone()
                    .oneshot(request(&url, lang, &admin_cookie))
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK, "{url} ({lang})");
                let request_id: Uuid = response.headers()["x-request-id"]
                    .to_str()
                    .unwrap()
                    .parse()
                    .unwrap();
                let body = to_bytes(response.into_body(), 200000).await.unwrap();
                if extension.is_empty() {
                    let html = std::str::from_utf8(&body).unwrap();
                    assert!(html.contains(&format!("lang=\"{lang}\"")));
                    if suffix == "/economy" {
                        assert!(html.contains("href=\"/admin/analytics\""));
                    } else {
                        for (linked, _) in views {
                            assert!(html.contains(&format!("href=\"/admin/analytics{linked}\"")));
                        }
                    }
                    if suffix == "/creatures" {
                        assert!(html.contains("fixture/creature"));
                    }
                } else {
                    let data: Value = serde_json::from_slice(&body).unwrap();
                    if suffix == "/creatures" {
                        assert_eq!(data["state"], "available");
                        assert_eq!(data["cells"][0]["key"], "fixture/creature");
                    }
                }
                let audit: (Uuid, String, String) =
                    sqlx::query_as("SELECT actor,action,target FROM audit_log WHERE request_id=$1")
                        .bind(request_id)
                        .fetch_one(&pool)
                        .await
                        .unwrap();
                assert_eq!(audit, (admin, "admin.analytics.read".into(), target));
            }
        }
    }
    let denied = app
        .oneshot(request(
            "/admin/analytics/creatures/data",
            "en",
            &support_cookie,
        ))
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM audit_log WHERE actor=$1 AND action='admin.analytics.denied'"
        )
        .bind(support)
        .fetch_one(&pool)
        .await
        .unwrap(),
        1
    );
    let disabled = configured(false).unwrap();
    for lang in ["pl", "en"] {
        for (suffix, filter) in views {
            for extension in ["", "/data"] {
                let url = format!("/admin/analytics{suffix}{extension}{filter}");
                let response = disabled
                    .clone()
                    .oneshot(request(&url, lang, &admin_cookie))
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::NOT_FOUND, "{url} ({lang})");
                assert!(!response.headers().contains_key("x-request-id"));
            }
        }
    }
    clean(pool, root, name).await;
}

#[tokio::test]
async fn postgres_audit_before_read_outage_and_rbac_denials() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some((pool, root, name)) = database().await else {
        eprintln!("PORTAL_TEST_DATABASE_URL unset");
        return;
    };
    let admin = staff(&pool, "platform_admin").await;
    let support = staff(&pool, "support").await;
    let mut unconfirmed = admin;
    unconfirmed.mfa_satisfied = false;
    sqlx::query("INSERT INTO roles(key) VALUES('custom_analytics')")
        .execute(&pool)
        .await
        .unwrap();
    let custom = staff(&pool, "custom_analytics").await;
    for actor in [
        None,
        Some(support),
        Some(custom),
        Some(unconfirmed),
        Some(crate::web::StaffIdentity {
            account: Uuid::now_v7(),
            mfa_satisfied: true,
        }),
    ] {
        let before: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_log WHERE action='admin.analytics.denied'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        for path in [
            "/admin/analytics",
            "/admin/analytics/economy",
            "/admin/analytics/economy/data",
        ] {
            assert_eq!(
                get(panel(pool.clone(), actor, true), path).await.status(),
                StatusCode::FORBIDDEN
            );
        }
        let after: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_log WHERE action='admin.analytics.denied'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(after, before + 3);
    }
    for path in [
        "/admin/analytics",
        "/admin/analytics/creatures",
        "/admin/analytics/activity",
        "/admin/analytics/levels",
        "/admin/analytics/health",
        "/admin/analytics/economy",
        "/admin/analytics/economy/data",
        "/admin/analytics/data",
    ] {
        let response = get(panel(pool.clone(), Some(admin), true), path).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "no-store, private"
        );
        assert_eq!(
            response.headers()[header::STRICT_TRANSPORT_SECURITY],
            "max-age=63072000; includeSubDomains"
        );
        assert_eq!(
            response.headers()[header::X_CONTENT_TYPE_OPTIONS],
            "nosniff"
        );
        assert_eq!(
            response.headers()[header::REFERRER_POLICY],
            "strict-origin-when-cross-origin"
        );
        assert!(
            response.headers()[header::CONTENT_SECURITY_POLICY]
                .to_str()
                .unwrap()
                .contains("frame-ancestors 'none'")
        );
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_log WHERE action='admin.analytics.read' AND target=$1",
        )
        .bind(path)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 1);
        let body = to_bytes(response.into_body(), 100000).await.unwrap();
        assert!(
            String::from_utf8_lossy(&body)
                .to_lowercase()
                .contains("unavailable")
        );
    }
    let authorizer = crate::rbac::Authorizer::new(pool.clone(), Identity(Some(admin)));
    let context = crate::rbac::CheckContext {
        account: admin.account,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: None,
    };
    let role: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE key='custom_analytics'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(matches!(
        authorizer
            .change(
                context,
                Uuid::now_v7(),
                crate::rbac::Change::SetPermissions {
                    role,
                    permissions: &[crate::rbac::Permission::AdminAnalyticsView]
                }
            )
            .await,
        Err(crate::rbac::Error::Denied)
    ));
    assert!(matches!(
        authorizer
            .change(
                context,
                Uuid::now_v7(),
                crate::rbac::Change::CreateRole {
                    key: "analyst_new",
                    permissions: &[crate::rbac::Permission::AdminAnalyticsExport]
                }
            )
            .await,
        Err(crate::rbac::Error::Denied)
    ));
    assert!(
        sqlx::query(
            "INSERT INTO role_permissions(role_id,permission) VALUES($1,'admin.analytics.view')"
        )
        .bind(role)
        .execute(&pool)
        .await
        .is_err()
    );
    sqlx::query("DELETE FROM role_permissions WHERE permission='admin.analytics.view'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        get(
            panel(pool.clone(), Some(admin), true),
            "/admin/analytics/data"
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    sqlx::query("INSERT INTO role_permissions(role_id,permission) SELECT id,'admin.analytics.view' FROM roles WHERE key='platform_admin'").execute(&pool).await.unwrap();
    sqlx::raw_sql("CREATE FUNCTION reject_test_access_audit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'test audit outage'; END $$; CREATE TRIGGER test_access_audit_outage BEFORE INSERT ON audit_log FOR EACH STATEMENT EXECUTE FUNCTION reject_test_access_audit()")
        .execute(&pool).await.unwrap();
    for actor in [Some(admin), None] {
        let response = get(panel(pool.clone(), actor, true), "/admin/analytics/data").await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            to_bytes(response.into_body(), 100000)
                .await
                .unwrap()
                .is_empty()
        );
    }
    clean(pool, root, name).await;
}

#[tokio::test]
async fn postgres_retention_privacy_watermark_and_baseline_gates() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some((pool, root, name)) = database().await else {
        eprintln!("PORTAL_TEST_DATABASE_URL unset");
        return;
    };
    let s = store(pool.clone()).await;
    let admin = staff(&pool, "platform_admin").await;
    let mut p = page();
    publish(&s, &p).await.unwrap();
    apply(&s, &commit(&p)).await.unwrap();
    let path = format!(
        "/admin/analytics/data?world={}&family=creature_kills_daily&start={}&end={}",
        p.world_id, p.bucket_start, p.bucket_end
    );
    let response = get(panel(pool.clone(), Some(admin), true), &path).await;
    let body = to_bytes(response.into_body(), 100000).await.unwrap();
    assert!(String::from_utf8_lossy(&body).contains("unavailable"));
    // TEST ONLY: represents an already-accepted baseline for read-boundary tests.
    // No production API can create this evidence before §10.6 is accepted.
    sqlx::query("UPDATE admin_analytics.generations SET baseline_digest=$1,baseline_cut=1,accepted_at=now()").bind("a".repeat(64)).execute(&pool).await.unwrap();
    sqlx::query("UPDATE admin_analytics.fence SET active_generation=(SELECT id FROM admin_analytics.generations LIMIT 1)").execute(&pool).await.unwrap();
    let current = now();
    let mut w: wire::Watermark =
        serde_json::from_slice(&std::fs::read(format!("{FIXTURE}/valid/watermark.json")).unwrap())
            .unwrap();
    w.complete_through = current.to_string();
    w.observed_at = current.to_string();
    let raw = serde_json::to_vec(&w).unwrap();
    s.ingest(
        wire::parse("watermark", &raw, current).unwrap(),
        &raw,
        current,
    )
    .await
    .unwrap();
    let response = get(panel(pool.clone(), Some(admin), true), &path).await;
    let body = to_bytes(response.into_body(), 100000).await.unwrap();
    assert!(String::from_utf8_lossy(&body).contains("\"visible\""));
    let game_viewer = staff(&pool, "game_viewer").await;
    for path in [&path, &path.replacen("/data?", "?", 1)] {
        let response = get(panel(pool.clone(), Some(game_viewer), true), path).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(
            to_bytes(response.into_body(), 100000)
                .await
                .unwrap()
                .is_empty()
        );
    }
    sqlx::raw_sql(
        "CREATE FUNCTION reject_analytics_audit_commit() RETURNS trigger LANGUAGE plpgsql AS
         $$ BEGIN RAISE EXCEPTION 'test audit commit failure'; END $$;
         CREATE CONSTRAINT TRIGGER analytics_audit_commit_failure AFTER INSERT ON audit_log
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW WHEN (NEW.action = 'admin.analytics.read')
         EXECUTE FUNCTION reject_analytics_audit_commit()",
    )
    .execute(&pool)
    .await
    .unwrap();
    let response = get(panel(pool.clone(), Some(admin), true), &path).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        to_bytes(response.into_body(), 100000)
            .await
            .unwrap()
            .is_empty()
    );
    sqlx::query("DROP TRIGGER analytics_audit_commit_failure ON audit_log")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE admin_analytics.watermarks SET observed=$1::text::numeric,cut=$1::text::numeric",
    )
    .bind((current - 121).to_string())
    .execute(&pool)
    .await
    .unwrap();
    let response = get(panel(pool.clone(), Some(admin), true), &path).await;
    let body = to_bytes(response.into_body(), 100000).await.unwrap();
    assert!(String::from_utf8_lossy(&body).contains("unavailable"));
    sqlx::query(
        "UPDATE admin_analytics.watermarks SET observed=$1::text::numeric,cut=$1::text::numeric",
    )
    .bind(current.to_string())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE admin_analytics.fence SET privacy_floor='policy-2'")
        .execute(&pool)
        .await
        .unwrap();
    let response = get(panel(pool.clone(), Some(admin), true), &path).await;
    let body = to_bytes(response.into_body(), 100000).await.unwrap();
    assert!(String::from_utf8_lossy(&body).contains("unavailable"));
    sqlx::query("UPDATE admin_analytics.fence SET privacy_floor='policy-1'")
        .execute(&pool)
        .await
        .unwrap();
    for family in [
        wire::Family::WorldActivityHourly,
        wire::Family::CharactersCreatedDaily,
        wire::Family::EconomyTradesDaily,
    ] {
        p.family = family;
        p.rows[0].key = "world".into();
        p.rows[0].values = if family == wire::Family::WorldActivityHourly {
            vec!["0".into(); 4]
        } else if family == wire::Family::EconomyTradesDaily {
            vec!["0".into(); 2]
        } else {
            vec!["0".into()]
        };
        let end = (current - family.retention() - 86400) / family.interval() * family.interval();
        p.bucket_start = (end - family.interval()).to_string();
        p.bucket_end = end.to_string();
        p.source_observed_at = (end + 86400).to_string();
        let raw = serde_json::to_vec(&p).unwrap();
        let at = end + 86400;
        s.ingest(wire::parse("page", &raw, at).unwrap(), &raw, at)
            .await
            .unwrap();
        let c = commit(&p);
        let raw = serde_json::to_vec(&c).unwrap();
        s.ingest(wire::parse("commit", &raw, at).unwrap(), &raw, at)
            .await
            .unwrap();
        w.family = family;
        let raw = serde_json::to_vec(&w).unwrap();
        s.ingest(
            wire::parse("watermark", &raw, current).unwrap(),
            &raw,
            current,
        )
        .await
        .unwrap();
        let prefix = if family.economy() {
            "/admin/analytics/economy/data"
        } else {
            "/admin/analytics/data"
        };
        let family = serde_json::to_value(family).unwrap();
        let path = format!(
            "{prefix}?world={}&family={}&start={}&end={}",
            p.world_id,
            family.as_str().unwrap(),
            p.bucket_start,
            p.bucket_end
        );
        let response = get(panel(pool.clone(), Some(admin), true), &path).await;
        let body = to_bytes(response.into_body(), 100000).await.unwrap();
        let body = String::from_utf8_lossy(&body);
        assert!(body.contains("expired"), "{body}");
        assert!(!body.contains("\"values\":[\"0\"]"));
    }
    store::purge(&pool, current).await.unwrap();
    let retained:i64=sqlx::query_scalar("SELECT count(*) FROM admin_analytics.rows WHERE family IN ('world_activity_hourly','characters_created_daily')").fetch_one(&pool).await.unwrap();
    assert_eq!(retained, 0);
    sqlx::query("UPDATE admin_analytics.pages SET staged_at=now()-interval '25 hours'")
        .execute(&pool)
        .await
        .unwrap();
    store::purge(&pool, current).await.unwrap();
    let staged: i64 = sqlx::query_scalar("SELECT count(*) FROM admin_analytics.pages")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(staged, 0);
    clean(pool, root, name).await;
}

#[tokio::test]
async fn postgres_host_gate_refuses_before_session_and_audit() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some((pool, root, name)) = database().await else {
        eprintln!("PORTAL_TEST_DATABASE_URL unset");
        return;
    };
    for (host, duplicate, enabled, present) in [
        ("public.test", false, true, true),
        ("staff.test", true, true, true),
        ("staff.test", false, false, true),
        ("staff.test", false, true, false),
        ("public.test", false, false, false),
    ] {
        let app = web::router(
            pool.clone(),
            Config {
                present,
                ..Config::default()
            },
            crate::web::PanelConfig {
                admin_panel: enabled,
                host: "staff.test".into(),
            },
            Identity(None),
            Identity(None),
        );
        // An invalid cookie would be rejected by session middleware if the outer
        // host guard did not return first. Repeated probes must write no audit.
        for _ in 0..3 {
            let mut request = Request::get("/admin/analytics/economy")
                .header("host", host)
                .header("cookie", "__Host-oteryn_session=invalid")
                .body(Body::empty())
                .unwrap();
            if duplicate {
                request.headers_mut().append(
                    header::HOST,
                    axum::http::HeaderValue::from_static("staff.test"),
                );
            }
            assert_eq!(
                app.clone().oneshot(request).await.unwrap().status(),
                StatusCode::NOT_FOUND
            );
        }
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM audit_log")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
    let support = staff(&pool, "support").await;
    let request_id = Uuid::now_v7();
    let response = get(
        panel(pool.clone(), Some(support), true).layer(axum::Extension(
            oteryn_web::observability::RequestId(request_id),
        )),
        "/admin/analytics",
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        response.headers()["x-request-id"].to_str().unwrap(),
        request_id.to_string()
    );
    let denied: (Option<Uuid>, String, Uuid) =
        sqlx::query_as("SELECT actor,action,request_id FROM audit_log")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        denied,
        (
            Some(support.account),
            "admin.analytics.denied".into(),
            request_id
        )
    );
    let anonymous_id = Uuid::now_v7();
    let app = panel(pool.clone(), None, true).layer(axum::Extension(
        oteryn_web::observability::RequestId(anonymous_id),
    ));
    let unknown_path = format!("/admin/analytics/{}", "x".repeat(256));
    assert_eq!(
        get(app.clone(), &unknown_path).await.status(),
        StatusCode::NOT_FOUND
    );
    let response = get(app, "/admin/analytics/economy/data?filter=discard-me").await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        response.headers()["x-request-id"].to_str().unwrap(),
        anonymous_id.to_string()
    );
    let denied: Vec<(Option<Uuid>, String, String, Value, Value)> = sqlx::query_as(
        "SELECT actor,action,target,before,after FROM audit_log WHERE request_id=$1",
    )
    .bind(anonymous_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        denied,
        vec![(
            None,
            "admin.analytics.denied".into(),
            "/admin/analytics/economy/data".into(),
            Value::Null,
            serde_json::json!({"result":"denied"})
        )]
    );
    clean(pool, root, name).await;
}

#[tokio::test]
async fn postgres_refused_messages_preserve_epoch_and_active_generation() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some((pool, root, name)) = database().await else {
        eprintln!("PORTAL_TEST_DATABASE_URL unset");
        return;
    };
    let s = store(pool.clone()).await;
    let p = page();
    publish(&s, &p).await.unwrap();
    apply(&s, &commit(&p)).await.unwrap();
    let generation: Uuid = sqlx::query_scalar("SELECT id FROM admin_analytics.generations")
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE admin_analytics.fence SET active_generation=$1,rate_window=$2,rate_count=0",
    )
    .bind(generation)
    .bind((NOW / 60) as i64)
    .execute(&pool)
    .await
    .unwrap();
    let mut higher = p.clone();
    higher.analytics_epoch = "2".into();
    let w: wire::Watermark =
        serde_json::from_slice(&std::fs::read(format!("{FIXTURE}/valid/watermark.json")).unwrap())
            .unwrap();
    for wrong_policy in [true, false] {
        let limit = if wrong_policy { 0 } else { 1200 };
        sqlx::query("UPDATE admin_analytics.fence SET rate_count=$1")
            .bind(limit)
            .execute(&pool)
            .await
            .unwrap();
        let before:(String,Option<Uuid>,i32,i64)=sqlx::query_as("SELECT epoch::text,active_generation,rate_count,rate_window FROM admin_analytics.fence").fetch_one(&pool).await.unwrap();
        let mut page = higher.clone();
        if wrong_policy {
            page.privacy_policy_revision = "unaccepted-policy".into();
        }
        let mut watermark = w.clone();
        watermark.analytics_epoch = "2".into();
        watermark.privacy_policy_revision = page.privacy_policy_revision.clone();
        for (operation, raw) in [
            ("page", serde_json::to_vec(&page).unwrap()),
            ("commit", serde_json::to_vec(&commit(&page)).unwrap()),
            ("watermark", serde_json::to_vec(&watermark).unwrap()),
        ] {
            let result = s
                .ingest(wire::parse(operation, &raw, NOW).unwrap(), &raw, NOW)
                .await;
            assert!(if wrong_policy {
                matches!(result, Err(store::Error::Unavailable))
            } else {
                matches!(result, Err(store::Error::Rate))
            });
            let after:(String,Option<Uuid>,i32,i64)=sqlx::query_as("SELECT epoch::text,active_generation,rate_count,rate_window FROM admin_analytics.fence").fetch_one(&pool).await.unwrap();
            assert_eq!(after, before, "{operation}, wrong policy={wrong_policy}");
        }
    }
    sqlx::query("UPDATE admin_analytics.fence SET rate_count=0")
        .execute(&pool)
        .await
        .unwrap();
    let mut limited = s.clone();
    limited.rate = 1;
    assert!(matches!(
        apply(&limited, &commit(&higher)).await,
        Err(store::Error::Unavailable)
    ));
    let limited_result = apply(&limited, &commit(&higher)).await;
    sqlx::query("UPDATE admin_analytics.fence SET rate_count=0")
        .execute(&pool)
        .await
        .unwrap();
    assert!(matches!(limited_result, Err(store::Error::Rate)));

    // A dependency/capacity refusal must roll back the tentative fence too.
    assert!(matches!(
        apply(&s, &commit(&higher)).await,
        Err(store::Error::Unavailable)
    ));
    let mut capped = s.clone();
    capped.max_staging_bytes = 0;
    assert!(matches!(
        publish(&capped, &higher).await,
        Err(store::Error::Unavailable)
    ));
    let after: (String, Option<Uuid>) =
        sqlx::query_as("SELECT epoch::text,active_generation FROM admin_analytics.fence")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(after, ("1".into(), Some(generation)));
    assert_eq!(publish(&s, &higher).await.unwrap(), "accepted");
    let after: (String, Option<Uuid>) =
        sqlx::query_as("SELECT epoch::text,active_generation FROM admin_analytics.fence")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(after, ("2".into(), None));
    clean(pool, root, name).await;
}

#[tokio::test]
async fn postgres_reversible_analytics_migration_preserves_role_catalog() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some((pool, root, name)) = database_at(20261107140001).await else {
        eprintln!("PORTAL_TEST_DATABASE_URL unset");
        return;
    };
    sqlx::raw_sql(include_str!(
        "../../../../migrations/20261107140001_admin_analytics.down.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM pg_namespace WHERE nspname='admin_analytics')"
        )
        .fetch_one(&pool)
        .await
        .unwrap()
    );
    sqlx::raw_sql(include_str!(
        "../../../../migrations/20261107140001_admin_analytics.up.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    let grants:Vec<String>=sqlx::query_scalar("SELECT r.key FROM roles r JOIN role_permissions p ON p.role_id=r.id WHERE p.permission IN ('admin.analytics.view','admin.analytics.export') ORDER BY p.permission").fetch_all(&pool).await.unwrap();
    assert_eq!(grants, vec!["platform_admin", "platform_admin"]);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM admin_analytics.fence")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
    clean(pool, root, name).await;
}

#[test]
fn economy_contract_byte_exact_vectors() {
    for (name, op, hash) in [
        (
            "circulation",
            "page",
            "d17393e355da190bb5a9e04658519835fa4b55fcffb29f35625fc3d458794b0b",
        ),
        (
            "market",
            "page",
            "d6ee5157fef3e99e8da53a6bf8207d41fc3e07e46e3db42d9dbd1f26f8b017ac",
        ),
        (
            "commit-market",
            "commit",
            "d53044c346577e0cffe14962110b831b52054d2fda35c0e73ec5a6e8573e70db",
        ),
        (
            "watermark-market",
            "watermark",
            "49f9807db6bfa7102a73a738eebb235c94493018ed09c72fb25bf47b361d6e46",
        ),
    ] {
        let raw = std::fs::read(format!("{FIXTURE}/economy/{name}.json")).unwrap();
        assert_eq!(store::digest(&raw), hash);
        assert!(wire::parse(op, &raw, 1793664600).is_ok(), "{name}");
    }
}

fn economy_page(name: &str) -> wire::Page {
    serde_json::from_slice(&std::fs::read(format!("{FIXTURE}/economy/{name}.json")).unwrap())
        .unwrap()
}
fn economy_members() -> Vec<wire::Page> {
    let circulation = economy_page("circulation");
    let mut result = vec![circulation.clone(), economy_page("market")];
    for (family, keys, values) in [
        (
            "economy_flows_daily",
            vec![
                "creature_loot",
                "house_rent",
                "market_fee",
                "npc_service",
                "npc_trade",
                "refund",
            ],
            vec!["0", "0"],
        ),
        ("economy_trades_daily", vec!["world"], vec!["1", "5"]),
        (
            "economy_store_daily",
            vec!["refund/coin", "spent_in_game/coin"],
            vec!["1", "5"],
        ),
    ] {
        let mut p = circulation.clone();
        p.family = serde_json::from_value(serde_json::json!(family)).unwrap();
        p.rows = keys
            .into_iter()
            .map(|key| wire::Row {
                key: key.into(),
                state: "visible".into(),
                values: values.iter().map(|v| (*v).into()).collect(),
            })
            .collect();
        result.push(p);
    }
    result
}
#[test]
fn economy_low_n_depends_on_contributors_not_values() {
    // §11.5: an all-zero row with one to four contributors is a valid `low_n` row.
    for p in economy_members() {
        let mut rows = p.rows.clone();
        for row in rows.iter_mut().filter(|row| !row.values.is_empty()) {
            row.state = "low_n".into();
            row.values.iter_mut().for_each(|v| *v = "0".into());
        }
        assert!(wire::rows(p.family, &rows, true).is_ok(), "{:?}", p.family);
    }
}
#[test]
fn economy_member_validation_and_family_states() {
    for p in economy_members() {
        assert!(wire::rows(p.family, &p.rows, true).is_ok());
        assert!(wire::parse("page", &serde_json::to_vec(&p).unwrap(), NOW).is_ok());
        for state in ["visible", "low_n", "incomplete", "suppressed"] {
            let mut rows = p.rows.clone();
            rows[0].state = state.into();
            if matches!(state, "incomplete" | "suppressed") {
                rows[0].values.clear();
            }
            assert_eq!(
                wire::rows(p.family, &rows, true).is_ok(),
                state != "suppressed",
                "{:?} {state}",
                p.family
            );
            if state == "low_n" {
                rows[0].values.clear();
                assert!(wire::rows(p.family, &rows, true).is_err());
            }
            if state == "incomplete" {
                rows[0].values.push("1".into());
                assert!(wire::rows(p.family, &rows, true).is_err());
            }
        }
        let mut bad = p.clone();
        bad.rows[0].values = vec!["18446744073709551616".into()];
        assert!(wire::parse("page", &serde_json::to_vec(&bad).unwrap(), NOW).is_err());
        if p.rows.len() > 1 {
            let mut rows = p.rows.clone();
            rows.swap(0, 1);
            assert!(wire::rows(p.family, &rows, true).is_err());
            rows = p.rows.clone();
            rows[1].key = rows[0].key.clone();
            assert!(wire::rows(p.family, &rows, true).is_err());
        }
        if !matches!(
            p.family,
            wire::Family::EconomyMarketDaily | wire::Family::EconomyStoreDaily
        ) {
            let mut rows = p.rows.clone();
            rows.pop();
            assert!(wire::rows(p.family, &rows, true).is_err());
            let mut missing = p.clone();
            missing.rows = rows;
            assert!(wire::parse("page", &serde_json::to_vec(&missing).unwrap(), NOW).is_err());
            rows = p.rows.clone();
            rows[0].key = "extra".into();
            rows.sort_by(|a, b| a.key.cmp(&b.key));
            assert!(wire::rows(p.family, &rows, true).is_err());
        }
        let mut bad = p.clone();
        bad.source_observed_at = (wire::uint(&p.bucket_end).unwrap() + 86399).to_string();
        assert!(wire::parse("page", &serde_json::to_vec(&bad).unwrap(), NOW).is_err());
        bad = p.clone();
        bad.bucket_start = (wire::uint(&p.bucket_start).unwrap() + 1).to_string();
        assert!(wire::parse("page", &serde_json::to_vec(&bad).unwrap(), NOW).is_err());
    }
    for family in [
        wire::Family::CreatureKillsDaily,
        wire::Family::BossKillsDaily,
        wire::Family::PlayerDeathsDaily,
        wire::Family::WorldActivityHourly,
        wire::Family::CharactersCreatedDaily,
        wire::Family::LevelDistributionDaily,
    ] {
        let key = if family == wire::Family::LevelDistributionDaily {
            "unknown"
        } else {
            "world"
        };
        let mut row = wire::Row {
            key: key.into(),
            state: "low_n".into(),
            values: vec!["1".into()],
        };
        assert!(wire::rows(family, &[row.clone()], false).is_err());
        row.state = "suppressed".into();
        row.values.clear();
        assert!(wire::rows(family, &[row], false).is_ok());
    }
}
#[test]
fn economy_inclusive_bounds_fixed_zero_and_store_coverage() {
    for mut p in economy_members() {
        for row in &mut p.rows {
            row.state = "visible".into();
            let bounds: Vec<u64> = match p.family {
                wire::Family::EconomyCirculationDaily => vec![1_000_000_000_000_000_000],
                wire::Family::EconomyFlowsDaily => vec![
                    if matches!(
                        row.key.as_str(),
                        "house_rent" | "market_fee" | "npc_service"
                    ) {
                        0
                    } else {
                        1_000_000_000_000_000_000
                    },
                    if row.key == "creature_loot" {
                        0
                    } else {
                        1_000_000_000_000_000_000
                    },
                ],
                wire::Family::EconomyMarketDaily => vec![
                    1_000_000_000_000_000,
                    1_000_000_000_000_000_000,
                    1_000_000_000_000,
                    999_999_999_999,
                ],
                _ => vec![1_000_000_000_000, 1_000_000_000_000_000_000],
            };
            row.values = bounds.iter().map(u64::to_string).collect();
            assert!(wire::rows(p.family, std::slice::from_ref(row), false).is_ok());
            for (i, bound) in bounds.iter().enumerate() {
                let mut bad = row.clone();
                bad.values[i] = (bound + 1).to_string();
                assert!(
                    wire::rows(p.family, &[bad], false).is_err(),
                    "{:?} {} {i}",
                    p.family,
                    row.key
                );
            }
            for value in ["-1", "01", "1.0", "", "18446744073709551616"] {
                let mut bad = row.clone();
                bad.values[0] = value.into();
                assert!(wire::rows(p.family, &[bad], false).is_err());
            }
        }
    }
    let mut p = economy_page("market");
    for values in [["1", "0", "0", "0"], ["0", "0", "0", "1"]] {
        p.rows[0].values = values.map(str::to_owned).to_vec();
        assert!(wire::rows(p.family, &p.rows, true).is_err());
    }
    for key in ["/item", "bad key", "é", "", &"a".repeat(513)] {
        p.rows[0].key = key.into();
        assert!(wire::rows(p.family, &p.rows, false).is_err());
    }
    let mut p = economy_members().pop().unwrap();
    for key in [
        "purchased/coin",
        "coin",
        "spent_in_game/",
        "refund/a/b",
        "refund/é",
        "refund/a b",
        &format!("refund/{}", "a".repeat(129)),
    ] {
        let mut row = p.rows[0].clone();
        row.key = key.into();
        assert!(wire::rows(p.family, &[row], false).is_err());
    }
    assert!(wire::rows(p.family, &p.rows[..1], true).is_err());
    p.rows.clear();
    for i in 0..16 {
        for prefix in ["refund", "spent_in_game"] {
            p.rows.push(wire::Row {
                key: format!("{prefix}/c{i:02}.A_:-"),
                state: "visible".into(),
                values: vec!["0".into(); 2],
            });
        }
    }
    p.rows.sort_by(|a, b| a.key.cmp(&b.key));
    assert!(wire::rows(p.family, &p.rows, true).is_ok());
    p.rows.push(wire::Row {
        key: "spent_in_game/extra".into(),
        state: "visible".into(),
        values: vec!["0".into(); 2],
    });
    assert!(wire::rows(p.family, &p.rows, true).is_err());
}

async fn accept_test_baseline(pool: &PgPool) {
    // TEST ONLY; no production resync operation is introduced.
    sqlx::query("UPDATE admin_analytics.generations SET baseline_digest=$1,baseline_cut=1,accepted_at=now()")
        .bind("a".repeat(64)).execute(pool).await.unwrap();
    sqlx::query("UPDATE admin_analytics.fence SET active_generation=(SELECT id FROM admin_analytics.generations LIMIT 1)")
        .execute(pool).await.unwrap();
}
async fn economy_watermark(s: &store::Store, p: &wire::Page) {
    let current = now();
    let w = wire::Watermark {
        contract_version: 1,
        operation: "PublishAdminAnalyticsWatermarkV1".into(),
        source_authority: p.source_authority.clone(),
        family: p.family,
        world_id: p.world_id.clone(),
        analytics_epoch: p.analytics_epoch.clone(),
        privacy_policy_revision: p.privacy_policy_revision.clone(),
        complete_through: p.bucket_end.clone(),
        observed_at: current.to_string(),
    };
    let raw = serde_json::to_vec(&w).unwrap();
    s.ingest(
        wire::parse("watermark", &raw, current).unwrap(),
        &raw,
        current,
    )
    .await
    .unwrap();
}
#[tokio::test]
async fn postgres_economy_members_panel_and_refusal_fence() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some((pool, root, name)) = database().await else {
        return;
    };
    let s = store(pool.clone()).await;
    let admin = staff(&pool, "platform_admin").await;
    let mut members = economy_members();
    for p in &mut members {
        p.source_authority = "test-game".into();
        p.privacy_policy_revision = "policy-1".into();
        if p.rows[0].state == "visible" {
            p.rows[0].state = "low_n".into();
            if p.rows[0].values.iter().all(|v| v == "0") {
                p.rows[0].values[0] = "1".into();
            }
        }
        publish(&s, p).await.unwrap();
        apply(&s, &commit(p)).await.unwrap();
        economy_watermark(&s, p).await;
    }
    accept_test_baseline(&pool).await;
    let p = &members[0];
    let path = format!(
        "/admin/analytics/economy?world={}&start={}&end={}",
        p.world_id, p.bucket_start, p.bucket_end
    );
    let response = get(panel(pool.clone(), Some(admin), true), &path).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CACHE_CONTROL],
        "no-store, private"
    );
    let body = String::from_utf8(
        to_bytes(response.into_body(), 200000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    for text in [
        "48210377",
        "low-n (below five)",
        "depot source coverage not yet delivered by Game",
        "gold_in / gold_out",
        "median_unit_price",
        "purchased",
        "Platform wallet ledger",
        "spent_in_game/coin",
        "refund/coin",
        "Data cut",
        "freshness",
    ] {
        assert!(body.contains(text), "{text}");
    }
    assert!(!body.contains("/characters/"));
    assert!(!body.contains("/journal"));
    let game_viewer = staff(&pool, "game_viewer").await;
    for path in [&path, &path.replacen("economy?", "economy/data?", 1)] {
        let response = get(panel(pool.clone(), Some(game_viewer), true), path).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(
            to_bytes(response.into_body(), 200000)
                .await
                .unwrap()
                .is_empty()
        );
    }
    let audit:i64=sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action='admin.analytics.read' AND target='/admin/analytics/economy'").fetch_one(&pool).await.unwrap();
    assert_eq!(audit, 1);
    for query in [
        "family=characters_created_daily",
        "account=0192f4a0-7c00-7000-8000-000000000001",
        "start=1793491200&end=1793664000",
        "start=1793491201&end=1793577601",
    ] {
        assert_eq!(
            get(
                panel(pool.clone(), Some(admin), true),
                &format!("/admin/analytics/economy?{query}")
            )
            .await
            .status(),
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(
        get(
            panel(pool.clone(), Some(admin), true),
            "/admin/analytics/data?family=economy_market_daily"
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    // Serve-time release delay is independent of the ingestion check.
    let recent_end = now() / 86400 * 86400;
    sqlx::query("UPDATE admin_analytics.subjects SET bucket_start=$1::text::numeric,bucket_end=$2::text::numeric WHERE family='economy_circulation_daily'")
        .bind((recent_end-86400).to_string()).bind(recent_end.to_string()).execute(&pool).await.unwrap();
    let recent = format!(
        "/admin/analytics/economy/data?world={}&start={}&end={recent_end}",
        p.world_id,
        recent_end - 86400
    );
    let response = get(panel(pool.clone(), Some(admin), true), &recent).await;
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 200000).await.unwrap()).unwrap();
    assert_eq!(body["groups"][0]["state"], "unavailable");
    assert_eq!(body["groups"][0]["cells"], serde_json::json!([]));
    sqlx::query("UPDATE admin_analytics.subjects SET bucket_start=$1::text::numeric,bucket_end=$2::text::numeric WHERE family='economy_circulation_daily'")
        .bind(&p.bucket_start).bind(&p.bucket_end).execute(&pool).await.unwrap();
    // Missing fixed key is detected at commit, rolling back a higher tentative epoch.
    let mut incomplete = p.clone();
    incomplete.analytics_epoch = "2".into();
    incomplete.rows.pop();
    incomplete.page_count = "2".into();
    let mut second = incomplete.clone();
    second.page_index = "1".into();
    second.rows = incomplete.rows.split_off(2);
    publish(&s, &incomplete).await.unwrap();
    publish(&s, &second).await.unwrap();
    let mut missing_commit = commit(&incomplete);
    missing_commit.row_count = "3".into();
    missing_commit
        .page_digests
        .push(store::digest(&serde_json::to_vec(&second).unwrap()));
    // Re-establish an old active generation to prove the refusal leaves it unchanged.
    sqlx::query("UPDATE admin_analytics.fence SET epoch=1,active_generation=(SELECT id FROM admin_analytics.generations LIMIT 1)").execute(&pool).await.unwrap();
    let before: (String, Option<Uuid>, i32, i64) = sqlx::query_as(
        "SELECT epoch::text,active_generation,rate_count,rate_window FROM admin_analytics.fence",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(matches!(
        apply(&s, &missing_commit).await,
        Err(store::Error::Invalid)
    ));
    let after: (String, Option<Uuid>, i32, i64) = sqlx::query_as(
        "SELECT epoch::text,active_generation,rate_count,rate_window FROM admin_analytics.fence",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(after, (before.0, before.1, before.2 + 1, before.3));
    let before = after;
    // Every malformed page must fail HTTP before it can affect the fence.
    let identities = Arc::new(
        guard::IdentityMap::new(vec![guard::Binding {
            identity: guard::Identity::san("economy-test").unwrap(),
            group: "game-admin-analytics".into(),
        }])
        .unwrap(),
    );
    let app = router(
        pool.clone(),
        Config {
            ingest: true,
            authority: "test-game".into(),
            privacy: "policy-1".into(),
            requests_per_minute: 1200,
            max_staging_bytes: 268435456,
            ..Config::default()
        },
        identities,
    );
    let mut invalids = Vec::new();
    for p in &members {
        let mut bad = p.clone();
        bad.analytics_epoch = "99".into();
        bad.rows[0].state = "suppressed".into();
        bad.rows[0].values.clear();
        invalids.push(bad);
        let mut bad = p.clone();
        bad.analytics_epoch = "99".into();
        bad.rows[0].values[0] = "1000000000000000001".into();
        invalids.push(bad);
        let mut bad = p.clone();
        bad.analytics_epoch = "99".into();
        bad.rows[0].state = "low_n".into();
        bad.rows[0].values.clear();
        invalids.push(bad);
    }
    for bad in invalids {
        let raw = serde_json::to_vec(&bad).unwrap();
        let mut request = Request::post("/internal/v1/admin-analytics/page")
            .header("content-type", "application/json")
            .body(Body::from(raw))
            .unwrap();
        request
            .extensions_mut()
            .insert(guard::VerifiedClient::from_verified_tls13_http11(
                guard::Identity::san("economy-test").unwrap(),
            ));
        assert_eq!(
            app.clone().oneshot(request).await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );
        let after:(String,Option<Uuid>,i32,i64)=sqlx::query_as("SELECT epoch::text,active_generation,rate_count,rate_window FROM admin_analytics.fence").fetch_one(&pool).await.unwrap();
        assert_eq!(before, after);
    }
    // Audit failure prevents values from leaving either economy response.
    sqlx::raw_sql("CREATE FUNCTION reject_economy_audit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'test outage'; END $$; CREATE TRIGGER economy_audit_outage BEFORE INSERT ON audit_log FOR EACH STATEMENT EXECUTE FUNCTION reject_economy_audit()") .execute(&pool).await.unwrap();
    for path in [&path, &path.replacen("economy?", "economy/data?", 1)] {
        let response = get(panel(pool.clone(), Some(admin), true), path).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            to_bytes(response.into_body(), 200000)
                .await
                .unwrap()
                .is_empty()
        );
    }
    clean(pool, root, name).await;
}
#[tokio::test]
async fn postgres_economy_migration_rollback_reapply() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some((pool, root, name)) = database().await else {
        return;
    };
    let s = store(pool.clone()).await;
    let p = page();
    publish(&s, &p).await.unwrap();
    apply(&s, &commit(&p)).await.unwrap();
    let before: (String, i64) = sqlx::query_as(
        "SELECT epoch::text,(SELECT count(*) FROM admin_analytics.rows) FROM admin_analytics.fence",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    for _ in 0..2 {
        sqlx::raw_sql(include_str!(
            "../../../../migrations/20261107170001_admin_analytics_economy.down.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::raw_sql(include_str!(
            "../../../../migrations/20261107170001_admin_analytics_economy.up.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
    }
    let after: (String, i64) = sqlx::query_as(
        "SELECT epoch::text,(SELECT count(*) FROM admin_analytics.rows) FROM admin_analytics.fence",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(before, after);
    let mut p = economy_page("market");
    p.source_authority = "test-game".into();
    p.privacy_policy_revision = "policy-1".into();
    publish(&s, &p).await.unwrap();
    apply(&s, &commit(&p)).await.unwrap();
    // Rollback with low_n data fails transactionally without losing fences/data.
    let mut tx = pool.begin().await.unwrap();
    assert!(
        sqlx::raw_sql(include_str!(
            "../../../../migrations/20261107170001_admin_analytics_economy.down.sql"
        ))
        .execute(&mut *tx)
        .await
        .is_err()
    );
    tx.rollback().await.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM admin_analytics.rows WHERE state='low_n'"
        )
        .fetch_one(&pool)
        .await
        .unwrap(),
        1
    );
    clean(pool, root, name).await;
}

#[test]
fn economy_wire_refuses_non_strings_unknown_members_and_purchased() {
    let p = economy_page("market");
    let raw = String::from_utf8(serde_json::to_vec(&p).unwrap()).unwrap();
    for value in ["-1", "1.5", "null"] {
        let bad = raw.replacen("\"412\"", value, 1);
        assert!(wire::parse("page", bad.as_bytes(), NOW).is_err());
    }
    for bad in [
        raw.replace("economy_market_daily", "economy_purchased_daily"),
        raw.replace("\"rows\":[", "\"account_id\":\"hidden\",\"rows\":["),
    ] {
        assert!(wire::parse("page", bad.as_bytes(), NOW).is_err());
    }
}

#[tokio::test]
async fn postgres_platform_purchased_units_empty_day_and_boundaries() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some((pool, root, name)) = database().await else {
        return;
    };
    let admin = staff(&pool, "platform_admin").await;
    let start = now() / 86400 * 86400 - 2 * 86400;
    let account = Uuid::now_v7();
    sqlx::query("INSERT INTO wallet_accounts(account_id) VALUES($1)")
        .bind(account)
        .execute(&pool)
        .await
        .unwrap();
    for (currency, coins, minor, at, kind) in [
        ("PLN", 100, 250, start, "top_up"),
        ("EUR", 200, 999, start + 86399, "top_up"),
        ("PLN", 400, 500, start + 86400, "top_up"),
        ("PLN", 500, 600, start, "adjustment"),
    ] {
        let id = Uuid::now_v7();
        sqlx::query("INSERT INTO store_web_topups(operation_id,account_id,package_key,coins,minor_units,currency,payment_intent_id) VALUES($1,$2,'fixed',$3,$4,$5,$6)")
            .bind(Uuid::now_v7()).bind(account).bind(coins as i64).bind(minor as i64).bind(currency).bind(id).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO wallet_operations(id,kind,account_id,amount) VALUES($1,$2,$3,$4)")
            .bind(id)
            .bind(kind)
            .bind(account)
            .bind(coins as i64)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO wallet_entries(id,operation_id,account_id,available_delta,reserved_delta,created_at) VALUES($1,$2,$3,$4,0,to_timestamp($5::double precision))")
            .bind(Uuid::now_v7()).bind(id).bind(account).bind(coins as i64).bind(at as f64).execute(&pool).await.unwrap();
    }
    let mut tx = pool.begin().await.unwrap();
    let v = purchased::read_in(&mut tx, start, start + 86400)
        .await
        .unwrap();
    assert_eq!((v.count.as_str(), v.coins.as_str()), ("2", "300"));
    assert_eq!(
        v.paid
            .iter()
            .map(|p| (p.currency.as_str(), p.minor_units.as_str()))
            .collect::<Vec<_>>(),
        vec![("EUR", "999"), ("PLN", "250")]
    );
    let empty = purchased::read_in(&mut tx, start - 86400, start)
        .await
        .unwrap();
    assert_eq!((empty.count.as_str(), empty.coins.as_str()), ("0", "0"));
    assert!(empty.paid.is_empty());
    assert!(
        purchased::read_in(&mut tx, start + 1, start + 86401)
            .await
            .is_err()
    );
    tx.rollback().await.unwrap();
    let path = format!(
        "/admin/analytics/economy/data?start={start}&end={}",
        start + 86400
    );
    let response = get(panel(pool.clone(), Some(admin), true), &path).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 200000).await.unwrap();
    let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let group = &value["groups"][5];
    assert_eq!(group["source"], "Platform");
    assert_eq!(group["state"], "available");
    assert_eq!(group["cells"][0]["key"], "purchased/coins");
    assert_eq!(group["cells"][0]["values"], serde_json::json!(["2", "300"]));
    assert_eq!(group["cells"][1]["key"], "paid/EUR/minor_units");
    assert!(!String::from_utf8_lossy(&body).contains(&account.to_string()));
    // Game freshness cannot qualify or invalidate the separate Platform source.
    assert_eq!(value["groups"][0]["state"], "unavailable");
    clean(pool, root, name).await;
}

#[tokio::test]
async fn a2_committed_revision_rejects_unreceipted_page_identity() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let (pool, root, name) = database().await.expect("PostgreSQL required");
    let s = store(pool.clone()).await;
    let mut p = page();
    publish(&s, &p).await.unwrap();
    apply(&s, &commit(&p)).await.unwrap();
    assert_eq!(publish(&s, &p).await.unwrap(), "accepted");
    p.page_index = "1".into();
    p.page_count = "2".into();
    assert!(matches!(publish(&s, &p).await, Err(store::Error::Conflict)));
    p.rows[0].values[0] = "9".into();
    assert!(matches!(publish(&s, &p).await, Err(store::Error::Conflict)));
    clean(pool, root, name).await;
    eprintln!(
        "a2_committed_revision_rejects_unreceipted_page_identity duration: {:?}",
        started.elapsed()
    );
}
#[tokio::test]
async fn a2_blocked_purge_refuses_browser_reads_without_pool_exhaustion() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let started = std::time::Instant::now();
    let (pool, root, name) = database().await.expect("PostgreSQL required");
    let s = store(pool.clone()).await;
    publish(&s, &page()).await.unwrap();
    sqlx::query("UPDATE admin_analytics.pages SET staged_at=now()-interval '2 days'")
        .execute(&pool)
        .await
        .unwrap();
    let admin = staff(&pool, "platform_admin").await;
    let mut blocker = pool.begin().await.unwrap();
    sqlx::query("SELECT * FROM admin_analytics.pages FOR UPDATE")
        .fetch_all(&mut *blocker)
        .await
        .unwrap();
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
    let purge_pool = pool.clone();
    let purge = tokio::spawn(async move { store::purge(&purge_pool, NOW).await });
    // Observe the purge's advisory lock before issuing foreground reads.
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let held: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_locks WHERE database=(SELECT oid FROM pg_database WHERE datname=current_database()) AND $1=ANY(pg_blocking_pids(pid)) AND locktype='advisory' AND objid=71140001 AND granted)").bind(blocker_pid).fetch_one(&pool).await.unwrap();
            if held { break; } tokio::task::yield_now().await;
        }
    }).await.unwrap();
    for path in [
        "/admin/analytics",
        "/admin/analytics/economy",
        "/admin/analytics/economy/data",
    ] {
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            get(panel(pool.clone(), Some(admin), true), path),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
        tokio::time::timeout(
            std::time::Duration::from_millis(500),
            sqlx::query("SELECT 1").execute(&pool),
        )
        .await
        .unwrap()
        .unwrap();
    }
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(4), purge)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    blocker.rollback().await.unwrap();
    clean(pool, root, name).await;
    eprintln!(
        "a2_blocked_purge_refuses_browser_reads_without_pool_exhaustion duration: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn a3_obsolete_epochs_do_not_block_staging() {
    let started = std::time::Instant::now();
    for same_bucket in [false, true] {
        let (pool, root, name) = database().await.expect("PostgreSQL required");
        let s = store(pool.clone()).await;
        let mut obsolete = page();
        obsolete.world_id = Uuid::now_v7().to_string();
        obsolete.page_count = "2".into();
        for revision in ["1", "2"] {
            obsolete.snapshot_revision = revision.into();
            publish(&s, &obsolete).await.unwrap();
        }
        let mut current = obsolete.clone();
        current.source_observed_at = NOW.to_string();
        current.analytics_epoch = "2".into();
        current.snapshot_revision = "1".into();
        current.page_count = "1".into();
        if !same_bucket {
            current.bucket_start = (wire::uint(&current.bucket_start).unwrap() + 86400).to_string();
            current.bucket_end = (wire::uint(&current.bucket_end).unwrap() + 86400).to_string();
        }
        assert_eq!(publish(&s, &current).await.unwrap(), "accepted");
        assert_eq!(apply(&s, &commit(&current)).await.unwrap(), "accepted");
        let receipts: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM admin_analytics.page_receipts WHERE world=$1 AND epoch=1",
        )
        .bind(Uuid::parse_str(&obsolete.world_id).unwrap())
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(receipts, 2);
        clean(pool, root, name).await;
    }
    eprintln!(
        "a3_obsolete_epochs_do_not_block_staging duration: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn a3_superseded_commit_replays_original_outcome() {
    let started = std::time::Instant::now();
    let (pool, root, name) = database().await.expect("PostgreSQL required");
    let s = store(pool.clone()).await;
    let mut p = page();
    p.snapshot_revision = "3".into();
    publish(&s, &p).await.unwrap();
    apply(&s, &commit(&p)).await.unwrap();
    let before: Vec<(String, serde_json::Value)> =
        sqlx::query_as("SELECT revision::text,values FROM admin_analytics.rows ORDER BY key")
            .fetch_all(&pool)
            .await
            .unwrap();
    p.snapshot_revision = "2".into();
    let c = commit(&p);
    assert_eq!(apply(&s, &c).await.unwrap(), "superseded");
    assert_eq!(apply(&s, &c).await.unwrap(), "superseded");
    let after: Vec<(String, serde_json::Value)> =
        sqlx::query_as("SELECT revision::text,values FROM admin_analytics.rows ORDER BY key")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(before, after);
    clean(pool, root, name).await;
    eprintln!(
        "a3_superseded_commit_replays_original_outcome duration: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn a3_receipt_outcome_migration_preserves_existing_receipts() {
    let started = std::time::Instant::now();
    let (pool, root, name) = database().await.expect("PostgreSQL required");
    let s = store(pool.clone()).await;
    let p = page();
    publish(&s, &p).await.unwrap();
    apply(&s, &commit(&p)).await.unwrap();
    let before: String = sqlx::query_scalar("SELECT digest FROM admin_analytics.receipts")
        .fetch_one(&pool)
        .await
        .unwrap();
    // Reconstruct the legacy receipt schema with a real previously accepted row.
    sqlx::query("ALTER TABLE admin_analytics.receipts DROP COLUMN outcome")
        .execute(&pool)
        .await
        .unwrap();
    for _ in 0..2 {
        sqlx::raw_sql(include_str!(
            "../../../../migrations/20261115211000_fix_a3-01a-admin_receipt_outcome.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
    }
    let after: (String, String) =
        sqlx::query_as("SELECT digest,outcome FROM admin_analytics.receipts")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(after, (before, "accepted".into()));
    assert_eq!(apply(&s, &commit(&p)).await.unwrap(), "accepted");
    assert!(
        sqlx::query("UPDATE admin_analytics.receipts SET outcome='unknown'")
            .execute(&pool)
            .await
            .is_err()
    );
    clean(pool, root, name).await;
    eprintln!(
        "a3_receipt_outcome_migration_preserves_existing_receipts duration: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn expired_bucket_commit_replays_superseded() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some((pool, root, name)) = database().await else {
        return;
    };
    let s = store(pool.clone()).await;
    let mut p = page();
    p.bucket_start = "86400".into();
    p.bucket_end = "172800".into();
    assert_eq!(publish(&s, &p).await.unwrap(), "superseded");
    let c = commit(&p);
    for _ in 0..2 {
        let outcome = apply(&s, &c).await;
        assert!(
            matches!(outcome, Ok("superseded")),
            "expired commit returned {outcome:?}"
        );
    }
    clean(pool, root, name).await;
}

#[tokio::test]
async fn committed_pages_release_staging_budget() {
    let _guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let Some((pool, root, name)) = database().await else {
        return;
    };
    let mut s = store(pool.clone()).await;
    let mut p = page();
    s.max_staging_bytes = serde_json::to_vec(&p).unwrap().len() as u64;
    assert_eq!(publish(&s, &p).await.unwrap(), "accepted");
    assert_eq!(apply(&s, &commit(&p)).await.unwrap(), "accepted");
    p.snapshot_revision = "2".into();
    let outcome = publish(&s, &p).await;
    assert!(
        matches!(outcome, Ok("accepted")),
        "next page returned {outcome:?}"
    );
    clean(pool, root, name).await;
}

#[tokio::test]
async fn backlog_analytics_empty_page_matches_data_state() {
    let _database_guard = oteryn_db::test_support::global_lock_guard().await.unwrap();
    let (pool, root, name) = database().await.expect("PostgreSQL required");
    let s = store(pool.clone()).await;
    let admin = staff(&pool, "platform_admin").await;
    let mut p = page();
    let current = now();
    let end = (current / 86400 - 2) * 86400;
    p.bucket_start = (end - 86400).to_string();
    p.bucket_end = end.to_string();
    p.source_observed_at = (end + 86400).to_string();
    p.rows.clear();
    let raw = serde_json::to_vec(&p).unwrap();
    s.ingest(wire::parse("page", &raw, current).unwrap(), &raw, current)
        .await
        .unwrap();
    let raw = serde_json::to_vec(&commit(&p)).unwrap();
    s.ingest(wire::parse("commit", &raw, current).unwrap(), &raw, current)
        .await
        .unwrap();
    accept_test_baseline(&pool).await;
    let w = wire::Watermark {
        contract_version: 1,
        operation: "PublishAdminAnalyticsWatermarkV1".into(),
        source_authority: p.source_authority.clone(),
        family: p.family,
        world_id: p.world_id.clone(),
        analytics_epoch: p.analytics_epoch.clone(),
        privacy_policy_revision: p.privacy_policy_revision.clone(),
        complete_through: current.to_string(),
        observed_at: current.to_string(),
    };
    let raw = serde_json::to_vec(&w).unwrap();
    s.ingest(
        wire::parse("watermark", &raw, current).unwrap(),
        &raw,
        current,
    )
    .await
    .unwrap();
    let query = format!(
        "?world={}&family=creature_kills_daily&start={}&end={}",
        p.world_id, p.bucket_start, p.bucket_end
    );
    let app = panel(pool.clone(), Some(admin), true);
    let response = get(
        app.clone(),
        &format!("/admin/analytics/creatures/data{query}"),
    )
    .await;
    let data: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 200000).await.unwrap()).unwrap();
    assert_eq!(data, serde_json::json!({"state":"available","cells":[]}));
    let response = get(app, &format!("/admin/analytics/creatures{query}")).await;
    let html = String::from_utf8(
        to_bytes(response.into_body(), 200000)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    clean(pool, root, name).await;
    assert!(html.contains("role=\"status\" data-state=\"available\""));
}
