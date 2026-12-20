use super::*;
use ed25519_dalek::{Signer, SigningKey};
use prost::Message;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, postgres::PgPoolOptions};

#[path = "../../../../test-support/rate_clock.rs"]
mod rate_clock;

type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;
const NOW: u64 = 1790000200;
/// The suite runs one day after the fixtures' observation time, well inside
/// their P90D retention, whatever the real date: the runtime clock and each
/// test schema's `clock_timestamp()` lag the wall clock by this one offset.
pub(super) fn clock_shift() -> i64 {
    static SHIFT: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *SHIFT.get_or_init(|| time::OffsetDateTime::now_utc().unix_timestamp() - (NOW as i64 + 86400))
}
fn vectors() -> std::result::Result<Vec<serde_json::Value>, serde_json::Error> {
    let v: serde_json::Value = serde_json::from_slice(include_bytes!("fixtures/snapshots.json"))?;
    Ok(v["vectors"].as_array().cloned().unwrap_or_default())
}
pub(super) fn wire(name: &str) -> std::result::Result<Vec<u8>, Box<dyn std::error::Error>> {
    vectors()?
        .iter()
        .find(|v| v["name"] == name)
        .and_then(|v| v["wire"].as_str())
        .map(|s| s.as_bytes().to_vec())
        .ok_or_else(|| "fixture missing".into())
}
fn flags() -> Flags {
    Flags {
        enabled: true,
        ingest: true,
        public: true,
        invalid_policy: false,
        accepted_sources: true,
        accepted_season_rules: true,
        accepted_final_freeze: true,
        accepted_pki: true,
    }
}
fn frozen_league<A: Authority>(pool: PgPool, authority: A) -> League<A> {
    League::new(pool, flags(), authority).with_read_clock(|| Ok(NOW))
}
#[test]
fn exact_pinned_files_and_wire_hashes() -> TestResult {
    for (bytes, expected) in [
        (
            include_bytes!("fixtures/snapshots.json").as_slice(),
            "e3a695d4ff9ca1e73bdd0f5a82184e098adb3b40970babe388bb2580c3586e30",
        ),
        (
            include_bytes!("fixtures/plat3_authority.proto").as_slice(),
            "d8a306474f5c01275e5d87c4fd056d8f6ccad2ec577e7640c6fd1c66b72dd642",
        ),
        (
            include_bytes!("fixtures/GAME_EVENT_FOUNDATION_REGISTRY.json").as_slice(),
            "5b84f471cae2a6d82875966edfded13cfe21bd2afeee0130697af777889cb8f1",
        ),
        (
            include_bytes!("fixtures/CROSS_REPOSITORY_CONTRACT_LOCK.json").as_slice(),
            "aa6f771bd709d0db246b511f38a7bd284f28666f1e31f4e83882aa62ec253742",
        ),
    ] {
        assert_eq!(schema::hash(bytes), expected);
    }
    for v in vectors()? {
        let raw = v["wire"].as_str().ok_or("wire missing")?.as_bytes();
        assert_eq!(schema::hash(raw), v["sha256"]);
        let s = schema::Snapshot::decode(raw, v["name"] == "tied_guilds_frozen", NOW)?;
        if let Some(h) = v["record_sha256"].as_str() {
            assert_eq!(schema::hash(&s.record()?), h);
        }
    }
    Ok(())
}
#[test]
fn ed25519_over_exact_fixture_bytes() -> TestResult {
    let key = SigningKey::from_bytes(&[42; 32]);
    for v in vectors()? {
        let raw = v["wire"].as_str().ok_or("wire missing")?.as_bytes();
        let sig = key.sign(raw).to_bytes();
        verify_ed25519(key.verifying_key().as_bytes(), raw, &sig)?;
        let mut changed = raw.to_vec();
        changed.push(b'\n');
        assert!(verify_ed25519(key.verifying_key().as_bytes(), &changed, &sig).is_err());
        assert!(
            verify_ed25519(
                SigningKey::from_bytes(&[43; 32]).verifying_key().as_bytes(),
                raw,
                &sig
            )
            .is_err()
        );
        assert!(verify_ed25519(key.verifying_key().as_bytes(), raw, &[]).is_err());
    }
    Ok(())
}
#[test]
fn strict_grammar_and_missing_facts() -> TestResult {
    let raw = wire("settlement")?;
    let s = String::from_utf8(raw.clone())?;
    for bad in [s.replace("\"contract_version\":1","\"contract_version\":1,\"contract_version\":1"),s.replace("\"RAID\"","null"),s.replace("\"RAID\"","\"UNKNOWN\""),s.replace("\"evidence_sha256\":[\"1a21174f6bb3c2c0c7111bc7babae10659b8c9b1dc56f251cb0e0f45c46b6219\"]","\"evidence_sha256\":[]"),s.replace("\"3\"","\"03\""),format!("{s}\n"),s.replace("\"RAID\"","\"R\\u0041ID\"")]{assert!(schema::Snapshot::decode(bad.as_bytes(),false,NOW).is_err());}
    assert!(schema::Snapshot::decode(&raw, false, NOW - 1000).is_err());
    assert!(schema::number("18446744073709551616", true).is_err());
    assert!(schema::id("0192a000-0000-4000-8000-000000000012").is_err());
    Ok(())
}
#[test]
fn correction_chain_and_freeze() -> TestResult {
    let a = schema::Snapshot::decode(&wire("settlement")?, false, NOW)?;
    let b = schema::Snapshot::decode(&wire("correction")?, false, NOW)?;
    let c = schema::Snapshot::decode(&wire("final_freeze")?, false, NOW)?;
    store::transition(&a, &b)?;
    store::transition(&b, &c)?;
    assert!(store::transition(&b, &a).is_err());
    let mut bad = b.clone();
    if let schema::Snapshot::Event(s) = &mut bad {
        s.event[0].lock_at = "1790000080".into();
    }
    assert!(store::transition(&a, &bad).is_err());
    let mut second = b.clone();
    if let schema::Snapshot::Event(s) = &mut second {
        s.event[0].correction_of = vec![schema::hash(&b.record()?)];
        s.event[0].evidence_sha256 = vec!["ab".repeat(32)];
    }
    store::transition(&b, &second)?;
    assert!(store::transition(&a, &second).is_err());
    Ok(())
}
#[test]
fn standings_order_bounds_and_checked_sums() -> TestResult {
    let raw = String::from_utf8(wire("tied_guilds_frozen")?)?;
    for bad in [
        raw.replace("\"rank\":\"2\"", "\"rank\":\"1\""),
        raw.replace("\"total_score\":\"10\"", "\"total_score\":\"11\""),
        raw.replace("\"score\":\"10\"", "\"score\":\"101\""),
        raw.replace(
            "\"source_complete_through\":\"1790000100\"",
            "\"source_complete_through\":\"1790000099\"",
        ),
    ] {
        assert!(schema::Snapshot::decode(bad.as_bytes(), true, NOW).is_err());
    }
    Ok(())
}
#[test]
fn defaults_and_clock_watermark_fail_closed() {
    assert!(!Flags::default().ready());
    for complete in [0, NOW - 30, NOW + 2] {
        assert!(
            !Fence {
                epoch: 3,
                recovery_generation: 1,
                complete_through: complete
            }
            .valid(NOW)
        );
    }
    assert!(
        Fence {
            epoch: 3,
            recovery_generation: 1,
            complete_through: NOW - 29
        }
        .valid(NOW)
    );
    assert!(
        !Fence {
            epoch: 3,
            recovery_generation: 0,
            complete_through: NOW
        }
        .valid(NOW)
    );
}
#[derive(Debug)]
struct Trusted {
    generation: u64,
    complete: u64,
}
impl Authority for Trusted {
    async fn fence(&self, _: &mut Transaction<'_, Postgres>, _: u64) -> Result<Fence> {
        Ok(Fence {
            epoch: 3,
            recovery_generation: self.generation,
            complete_through: self.complete,
        })
    }
    async fn verify(
        &self,
        _: &mut Transaction<'_, Postgres>,
        d: &Delivery<'_>,
        _: &schema::Snapshot,
    ) -> Result<()> {
        verify_ed25519(
            SigningKey::from_bytes(&[42; 32]).verifying_key().as_bytes(),
            d.wire,
            d.signature,
        )
    }
}
fn payload(raw: &[u8], season: bool) -> Result<Vec<u8>> {
    let s = schema::Snapshot::decode(raw, season, NOW)?;
    let record = s.record()?;
    if season {
        Ok(GuildSeasonStandingsDecidedV1 {
            record_sha256: Sha256::digest(&record).to_vec(),
            recovery_generation: 1,
            season_id: schema::id(s.subject())?.as_bytes().to_vec(),
        }
        .encode_to_vec())
    } else {
        let schema::Snapshot::Event(e) = s else {
            return Err(Error::Invalid);
        };
        let hex = e.event[0]
            .evidence_sha256
            .first()
            .ok_or(Error::Unavailable)?;
        let evidence = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).map_err(|_| Error::Invalid))
            .collect::<Result<Vec<_>>>()?;
        Ok(WorldEventOutcomeDecidedV1 {
            record: record.clone(),
            record_sha256: Sha256::digest(record).to_vec(),
            source_evidence_sha256: evidence,
            recovery_generation: 1,
            subject_event_id: schema::id(&e.event_id)?.as_bytes().to_vec(),
        }
        .encode_to_vec())
    }
}
fn delivery<'a>(
    raw: &'a [u8],
    payload: &'a [u8],
    sig: &'a [u8],
    id: Uuid,
    season: bool,
) -> Delivery<'a> {
    Delivery {
        envelope_id: id,
        transaction_id: id,
        ordinal: 1,
        count: 1,
        event_type: if season { 11 } else { 10 },
        occurred_at_unix_ms: (NOW * 1000) as i64,
        payload,
        wire: raw,
        signature: sig,
        recovery_generation: 1,
        finalized_at: Some(NOW),
    }
}
pub(super) struct Db {
    pub(super) pool: PgPool,
    admin: PgPool,
    schema: String,
}
impl Db {
    pub(super) async fn new() -> std::result::Result<Option<Self>, Box<dyn std::error::Error>> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("league DB tests skipped: PORTAL_TEST_DATABASE_URL unset");
            return Ok(None);
        };
        let admin = PgPool::connect(&url).await?;
        let schema = format!("league_{}", Uuid::now_v7().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let search = schema.clone();
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .after_connect(move |c, _| {
                let search = search.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path', $1 || ',pg_catalog', false)")
                        .bind(search)
                        .execute(c)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        oteryn_db::migrate(&pool).await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE FUNCTION clock_timestamp() RETURNS timestamptz LANGUAGE SQL VOLATILE
             AS 'SELECT pg_catalog.clock_timestamp() - make_interval(secs => {})'",
            clock_shift()
        )))
        .execute(&pool)
        .await?;
        sqlx::query("INSERT INTO world_status(id,name) VALUES($1,'Synthetic fixture world') ON CONFLICT DO NOTHING").bind(schema::id("0192a000-0000-7000-8000-000000000012")?).execute(&pool).await?;
        Ok(Some(Self {
            pool,
            admin,
            schema,
        }))
    }
    pub(super) async fn close(self) -> TestResult {
        self.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.admin, &self.schema).await?;
        self.admin.close().await;
        Ok(())
    }
}
#[tokio::test]
async fn league_audit_retention_removes_oldest_batch_first() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Db::new().await?.ok_or("PostgreSQL required")?;
    let league = frozen_league(
        db.pool.clone(),
        Trusted {
            generation: 1,
            complete: NOW,
        },
    );
    let retention = runtime::Retention {
        pool: db.pool.clone(),
    };
    for scheduled in [false, true] {
        // Insert the oldest row last so heap order differs from expiry order.
        sqlx::query(
            "WITH receipts AS (
                 INSERT INTO league_receipts(envelope_id,transaction_id,ordinal,event_count,fingerprint)
                 SELECT uuidv7(),uuidv7(),n,257,repeat('0',64) FROM generate_series(1,257) n
                 RETURNING envelope_id,transaction_id,ordinal
             )
             INSERT INTO league_audit(envelope_id,authority,family,world_id,subject_id,epoch,revision,
                                      recovery_generation,wire,payload,signature,received_at,occurred_at_unix_ms)
             SELECT envelope_id,'fixture','world_event_outcome',transaction_id,envelope_id,1,1,
                    1,''::bytea,''::bytea,''::bytea,1,(258-ordinal)*1000
             FROM receipts ORDER BY ordinal",
        )
        .execute(&db.pool)
        .await?;
        if scheduled {
            retention.run().await?;
        } else {
            league.expire(NOW).await?;
        }
        let remaining: Vec<i64> =
            sqlx::query_scalar("DELETE FROM league_audit RETURNING occurred_at_unix_ms")
                .fetch_all(&db.pool)
                .await?;
        assert_eq!(remaining, [257_000], "scheduled: {scheduled}");
    }
    db.close().await
}

#[tokio::test]
async fn database_replay_correction_freeze_and_retention() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let league = frozen_league(
        db.pool.clone(),
        Trusted {
            generation: 1,
            complete: NOW,
        },
    );
    for name in [
        "settlement",
        "correction",
        "final_freeze",
        "tied_guilds_frozen",
    ] {
        let season = name == "tied_guilds_frozen";
        let raw = wire(name)?;
        let p = payload(&raw, season)?;
        let sig = SigningKey::from_bytes(&[42; 32]).sign(&raw).to_bytes();
        let id = Uuid::now_v7();
        let (a, b) = tokio::join!(
            league.ingest(delivery(&raw, &p, &sig, id, season), NOW),
            league.ingest(delivery(&raw, &p, &sig, id, season), NOW)
        );
        a?;
        b?;
    }
    assert_eq!(league.read(NOW).await?.len(), 2);
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;
    let app = web::router(frozen_league(
        db.pool.clone(),
        Trusted {
            generation: 1,
            complete: NOW,
        },
    ));
    for lang in ["pl", "en"] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/{lang}/league"))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 100000).await?.to_vec())?;
        assert!(html.contains("Aldric Guild"));
        assert!(html.contains("Second Guild"));
        assert!(html.contains("timed-out"));
        assert!(!html.contains("<form"));
        if std::env::var("OTERYN_LEAGUE_RENDER_EVIDENCE").as_deref() == Ok("true") {
            std::fs::write(format!("/tmp/plat3-t94-{lang}.html"), html)?;
        }
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM league_audit")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 4);
    // Restart reconstructs exclusively from durable accepted evidence.
    let restarted = frozen_league(
        db.pool.clone(),
        Trusted {
            generation: 1,
            complete: NOW,
        },
    );
    assert_eq!(restarted.read(NOW).await?.len(), 2);
    let restored = frozen_league(
        db.pool.clone(),
        Trusted {
            generation: 2,
            complete: NOW,
        },
    );
    assert!(restored.read(NOW).await.is_err());
    let stale = frozen_league(
        db.pool.clone(),
        Trusted {
            generation: 1,
            complete: NOW - 30,
        },
    );
    assert!(stale.read(NOW).await.is_err());
    let raw = String::from_utf8(wire("final_freeze")?)?
        .replace(
            "\"projection_revision\":\"4\"",
            "\"projection_revision\":\"5\"",
        )
        .replace(
            "\"timed-out\"],\"decided_at\"",
            "\"completed\"],\"decided_at\"",
        )
        .into_bytes();
    let p = payload(&raw, false)?;
    let sig = SigningKey::from_bytes(&[42; 32]).sign(&raw).to_bytes();
    assert!(matches!(
        league
            .ingest(delivery(&raw, &p, &sig, Uuid::now_v7(), false), NOW)
            .await,
        Err(Error::Conflict)
    ));
    assert!(league.read(NOW).await.is_err());
    league.expire(NOW + 90 * 86400).await?;
    let audit: i64 = sqlx::query_scalar("SELECT count(*) FROM league_audit")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(audit, 0);
    let receipts: i64 = sqlx::query_scalar("SELECT count(*) FROM league_receipts")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(receipts, 4);
    db.close().await
}
fn current_settlement() -> std::result::Result<Vec<u8>, Box<dyn std::error::Error>> {
    let now = runtime::now()?;
    let end = now
        .checked_sub(5)
        .ok_or("settlement requires a valid clock")?;
    let mut snapshot: schema::EventSnapshot = serde_json::from_slice(&wire("settlement")?)?;
    snapshot.source_observed_at = end.to_string();
    let event = snapshot
        .event
        .first_mut()
        .ok_or("settlement event missing")?;
    event.scheduled_start = (end - 100).to_string();
    event.scheduled_end = end.to_string();
    event.lock_at = (end - 110).to_string();
    event.decided_at = vec![end.to_string()];
    Ok(serde_json::to_vec(&snapshot)?)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_league_requests_wait_for_read_slots() -> TestResult {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Db::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL is required")?;
    let dir = tempfile::tempdir()?;
    let config = real_config(dir.path());
    write_recovery(&config, "1")?;
    enqueue_publication(
        &db,
        &config,
        &publication(&config, admission::EVENT, current_settlement()?)?,
    )
    .await?;
    advance_watermarks(&db, &config, "3").await?;
    // Match the public listener: its landing admission queues requests before
    // they enter League's shorter, standalone admission path.
    let app = crate::with_browser_deadlines(web::router(League::new(
        db.pool.clone(),
        flags(),
        runtime::GameAuthority::new(config),
    )));
    // Warm the four reader connections and their statement caches on the
    // signed fixture before measuring contention. The publisher uses its own
    // connection so all four slots can reach the projection lock.
    let mut requests = tokio::task::JoinSet::new();
    for lang in ["pl", "en", "pl", "en"] {
        let request = Request::get(format!("/{lang}/league")).body(Body::empty())?;
        requests.spawn(app.clone().oneshot(request));
    }
    while let Some(response) = requests.join_next().await {
        assert_eq!(response??.status(), StatusCode::OK);
    }
    let relation = format!("{}.league_subjects", db.schema);
    let mut publisher = db.admin.acquire().await?;
    // Closing the dedicated session also releases the fence if setup or SQL fails.
    publisher.close_on_drop();
    sqlx::query(
        "CREATE FUNCTION pg_temp.finish_league_publication(subjects_table regclass)
         RETURNS boolean LANGUAGE plpgsql AS $$
         DECLARE
             stop_at timestamptz := clock_timestamp() + interval '2 seconds';
         BEGIN
             PERFORM pg_advisory_xact_lock(subjects_table::oid::int, 94000003);
             PERFORM pg_advisory_unlock(subjects_table::oid::int, 94000003);
             LOOP
                 IF EXISTS (
                     SELECT FROM pg_locks
                     WHERE locktype = 'advisory' AND NOT granted AND mode = 'ShareLock'
                       AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
                       AND classid = subjects_table::oid AND objid = 94000003 AND objsubid = 2
                       AND clock_timestamp() - waitstart > interval '275 milliseconds'
                 ) THEN
                     RETURN true;
                 END IF;
                 EXIT WHEN clock_timestamp() >= stop_at;
             END LOOP;
             RETURN false;
         END $$",
    )
    .execute(&mut *publisher)
    .await?;
    sqlx::query("SELECT pg_advisory_lock($1::regclass::oid::int, 94000003)")
        .bind(&relation)
        .execute(&mut *publisher)
        .await?;
    // Schedule more simultaneous reads than the four admitted PostgreSQL reads.
    for lang in ["pl", "en"].into_iter().cycle().take(12) {
        let request = Request::get(format!("/{lang}/league")).body(Body::empty())?;
        requests.spawn(app.clone().oneshot(request));
    }
    // Observe a real wait past both 100 ms and the standalone slot budget.
    // The session lock hands off to a transaction lock on the same backend.
    // The implicit commit follows the wait observation without a client round
    // trip, within the 400 ms landing read lock budget.
    let waited: bool = sqlx::query_scalar("SELECT pg_temp.finish_league_publication($1::regclass)")
        .bind(&relation)
        .fetch_one(&mut *publisher)
        .await?;
    publisher.close().await?;
    assert!(waited, "no League reader waited more than 275 ms");

    let mut statuses = Vec::new();
    while let Some(response) = requests.join_next().await {
        statuses.push(response??.status());
    }
    db.close().await?;
    assert_eq!(statuses, vec![StatusCode::OK; 12]);
    Ok(())
}

#[tokio::test]
async fn league_samples_clock_after_pool_admission_and_still_rejects_skew() -> TestResult {
    use std::{cell::Cell, future::Future, task::Poll};

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Db::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL is required")?;
    let dir = tempfile::tempdir()?;
    let config = real_config(dir.path());
    write_recovery(&config, "1")?;
    enqueue_publication(
        &db,
        &config,
        &publication(&config, admission::EVENT, current_settlement()?)?,
    )
    .await?;
    advance_watermarks(&db, &config, "3").await?;
    let league = League::new(
        db.pool.clone(),
        flags(),
        runtime::GameAuthority::new(config),
    );

    let expired = tokio::time::Instant::now();
    let sampled = Cell::new(false);
    assert!(
        league
            .read_with_clock(expired, || {
                sampled.set(true);
                runtime::now()
            })
            .await
            .is_err()
    );
    assert!(!sampled.get());

    let mut held = Vec::new();
    for _ in 0..db.pool.options().get_max_connections() {
        held.push(db.pool.acquire().await?);
    }
    let sampled = Cell::new(false);
    let mut read = std::pin::pin!(league.read_with_clock(
        crate::browser::landing_deadline(),
        || {
            sampled.set(true);
            runtime::now()
        }
    ));
    std::future::poll_fn(|cx| {
        assert!(matches!(read.as_mut().poll(cx), Poll::Pending));
        Poll::Ready(())
    })
    .await;
    assert!(
        !sampled.get(),
        "the clock must not run while the pool is occupied"
    );

    drop(held);
    assert_eq!(read.await?.len(), 1);
    assert!(sampled.get());
    assert!(matches!(
        league
            .read_with_clock(crate::browser::landing_deadline(), || Ok(
                runtime::now()?.saturating_sub(5)
            ))
            .await,
        Err(Error::Invalid)
    ));
    db.close().await
}

#[tokio::test]
async fn league_quota_isolated_by_trusted_client_source() -> TestResult {
    use axum::{
        Extension,
        body::Body,
        extract::ConnectInfo,
        http::{Request, StatusCode},
    };
    use oteryn_web::ratelimit::{RateLimiter, TrustedProxies};
    use std::net::SocketAddr;
    use tower::ServiceExt;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    rate_clock::install(&db.pool).await?;
    let proxy = "192.0.2.1:443".parse::<SocketAddr>()?;
    let mut limiter = RateLimiter::new(db.pool.clone());
    limiter.trusted_proxies = TrustedProxies::parse("192.0.2.1")?;
    let app = web::router(frozen_league(
        db.pool.clone(),
        Trusted {
            generation: 1,
            complete: NOW,
        },
    ))
    .layer(Extension(limiter));
    let request = |lang, forwarded| {
        Request::get(format!("/{lang}/league"))
            .extension(ConnectInfo(proxy))
            .header("x-forwarded-for", forwarded)
            .body(Body::empty())
    };

    let mut expired = request("pl", "198.51.100.1")?;
    expired
        .extensions_mut()
        .insert(oteryn_web::BoundedBrowserRead(tokio::time::Instant::now()));
    let refused = app.clone().oneshot(expired).await?;
    assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
    let charged: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM web_rate_limits WHERE limiter_name='public-game-data'",
    )
    .fetch_one(&db.pool)
    .await?;
    assert_eq!(charged, 0);

    for _ in 0..120 {
        let response = app.clone().oneshot(request("pl", "198.51.100.1")?).await?;
        assert_eq!(response.status(), StatusCode::OK);
    }
    let exhausted = app.clone().oneshot(request("en", "198.51.100.1")?).await?;
    let other_source = app.oneshot(request("en", "198.51.100.2")?).await?;
    assert_eq!(other_source.status(), StatusCode::OK);
    assert_eq!(exhausted.status(), StatusCode::TOO_MANY_REQUESTS);
    db.close().await
}

#[tokio::test]
async fn unavailable_defaults_and_http() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
        middleware::from_fn_with_state,
    };
    use oteryn_web::{chrome, session::SessionLayer};
    use tower::ServiceExt;
    let pool = PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    let disabled = web::router(League::new(pool.clone(), Flags::default(), Unavailable));
    assert_eq!(
        disabled
            .oneshot(Request::builder().uri("/en/league").body(Body::empty())?)
            .await?
            .status(),
        StatusCode::NOT_FOUND
    );
    let app = web::router(League::new(
        pool.clone(),
        Flags {
            enabled: true,
            public: true,
            ..Flags::default()
        },
        Unavailable,
    ))
    .layer(from_fn_with_state(
        chrome::Shell {
            registry: oteryn_ui::Registry::default(),
            sessions: SessionLayer::new(pool),
        },
        chrome::middleware,
    ));
    for (lang, heading, message) in [
        (
            "pl",
            "Wydarzenia świata i sezony gildii",
            "Autorytatywne wyniki są obecnie niedostępne.",
        ),
        (
            "en",
            "World events and guild seasons",
            "Authoritative results are currently unavailable.",
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/{lang}/league"))
                    .header("accept", "text/html")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            response.headers().get("x-oteryn-game-data"),
            Some(&axum::http::HeaderValue::from_static("unavailable"))
        );
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert_eq!(
            response.headers()["content-type"],
            "text/html; charset=utf-8"
        );
        assert_eq!(response.headers()["content-language"], lang);
        let body = to_bytes(response.into_body(), 100000).await?;
        let html = std::str::from_utf8(&body)?;
        assert!(html.contains(&format!("<html lang=\"{lang}\">")));
        let (_, main) = html
            .split_once("<main id=\"main\" class=\"league-page\" tabindex=\"-1\">")
            .ok_or("missing main landmark")?;
        let (main, _) = main.split_once("</main>").ok_or("unclosed main landmark")?;
        assert!(main.contains(&format!("<h1>{heading}</h1>")));
        assert!(main.contains(&format!("<p role=\"status\">{message}</p>")));
    }
    Ok(())
}

#[tokio::test]
async fn invalid_parsed_owner_policy_is_not_marked_as_missing_game_data() -> TestResult {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    let pool = PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    let policy = config::owner_policy_from(true, Ok("{".into()));
    let league = League::from_owner_policy(pool, policy, Unavailable);
    assert!(matches!(league.read(NOW).await, Err(Error::InvalidPolicy)));
    let response = web::router(league)
        .oneshot(Request::get("/en/league").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert!(!response.headers().contains_key("x-oteryn-game-data"));
    Ok(())
}

#[tokio::test]
async fn postgres_league_missing_feed_response_requires_working_database() -> TestResult {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let config = real_config(dir.path());
    write_recovery(&config, "1")?;
    let app = web::public_router(
        League::new(
            db.pool.clone(),
            flags(),
            runtime::GameAuthority::new(config.clone()),
        ),
        || NOW as i64,
        true,
    );
    let request = || Request::get("/en/league").body(Body::empty());

    let missing = app.clone().oneshot(request()?).await?;
    assert_eq!(missing.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(missing.headers()["x-oteryn-game-data"], "unavailable");

    std::fs::write(&config.recovery_file, "{")?;
    let invalid_recovery = app.clone().oneshot(request()?).await?;
    assert_eq!(invalid_recovery.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        !invalid_recovery
            .headers()
            .contains_key("x-oteryn-game-data")
    );

    write_recovery(&config, "1")?;
    db.pool.close().await;
    let failed_read = app.oneshot(request()?).await?;
    assert_eq!(failed_read.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(!failed_read.headers().contains_key("x-oteryn-game-data"));
    db.close().await
}

#[tokio::test]
async fn postgres_league_sample_lookup_qualifies_only_confirmed_absence() -> TestResult {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let config = real_config(dir.path());
    write_recovery(&config, "1")?;
    let app = |samples| {
        web::public_router(
            League::new(
                db.pool.clone(),
                flags(),
                runtime::GameAuthority::new(config.clone()),
            ),
            || NOW as i64,
            samples,
        )
    };
    let page = |app: axum::Router, status: StatusCode, qualified: bool| async move {
        for lang in ["pl", "en"] {
            let response = app
                .clone()
                .oneshot(Request::get(format!("/{lang}/league")).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), status, "{lang}");
            assert_eq!(
                response.headers().contains_key("x-oteryn-game-data"),
                qualified,
                "{lang}"
            );
        }
        Ok::<_, Box<dyn std::error::Error>>(())
    };

    let schema::Snapshot::Season(mut season) =
        schema::Snapshot::decode(&wire("tied_guilds_frozen")?, true, NOW)?
    else {
        return Err("missing frozen guild standings fixture".into());
    };
    season.source_authority = "staging-sample".into();
    let world = schema::id(&season.world_id)?;
    let fresh = schema::id(&season.season_id)?;
    let sample = serde_json::to_vec(&season)?;
    // The second row's payload is unreadable until retention clears it.
    for (subject, wire, finalized_at) in [
        (fresh, sample, None),
        (Uuid::now_v7(), b"{".to_vec(), Some(1_i64)),
    ] {
        sqlx::query(
            "INSERT INTO league_subjects(authority,family,world_id,subject_id,epoch,revision,
             recovery_generation,wire,content_hash,record_hash,final_state,finalized_at)
             VALUES ('staging-sample','guild_season',$1,$2,1,1,1,$3,repeat('0',64),repeat('0',64),true,
                     COALESCE($4, extract(epoch FROM now())::bigint))",
        )
        .bind(world)
        .bind(subject)
        .bind(wire)
        .bind(finalized_at)
        .execute(&db.pool)
        .await?;
    }

    let unavailable = StatusCode::SERVICE_UNAVAILABLE;
    page(app(false), unavailable, true).await?;
    page(app(true), unavailable, false).await?;

    runtime::Retention {
        pool: db.pool.clone(),
    }
    .run()
    .await?;
    let lengths: Vec<i32> = sqlx::query_scalar(
        "SELECT octet_length(wire) FROM league_subjects WHERE authority='staging-sample'
         ORDER BY octet_length(wire)",
    )
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(lengths.first(), Some(&0));
    // Readable samples are shown, labeled, while the status keeps reporting
    // the confirmed absence of the live feed.
    page(app(true), unavailable, true).await?;
    let response = app(true)
        .oneshot(Request::get("/en/league").body(Body::empty())?)
        .await?;
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024).await?;
    assert!(std::str::from_utf8(&body)?.contains("Sample standings"));
    db.close().await
}

#[tokio::test]
async fn invalid_owner_policy_is_not_marked_as_missing_game_data() -> TestResult {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    let pool = PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    let flags = config::owner_flags_from(true, Ok("{".into()));
    let league = League::new(pool, flags, Unavailable);
    assert!(matches!(league.read(NOW).await, Err(Error::InvalidPolicy)));
    let response = web::router(league)
        .oneshot(Request::get("/en/league").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(!response.headers().contains_key("x-oteryn-game-data"));
    assert_eq!(response.headers()["cache-control"], "no-store");
    Ok(())
}

#[tokio::test]
async fn database_league_missing_feed_marks_only_expected_unavailability() -> TestResult {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Db::new()
        .await?
        .ok_or("PORTAL_TEST_DATABASE_URL is required")?;
    let dir = tempfile::tempdir()?;
    let c = real_config(dir.path());
    write_recovery(&c, "1")?;
    let app = web::router(League::new(
        db.pool.clone(),
        flags(),
        runtime::GameAuthority::new(c.clone()),
    ));
    let request = || Request::get("/en/league").body(Body::empty());

    let missing = app.clone().oneshot(request()?).await?;
    assert_eq!(missing.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(missing.headers()["x-oteryn-game-data"], "unavailable");
    assert_eq!(missing.headers()["cache-control"], "no-store");

    std::fs::write(&c.recovery_file, b"{")?;
    let malformed = app.clone().oneshot(request()?).await?;
    assert_eq!(malformed.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(!malformed.headers().contains_key("x-oteryn-game-data"));

    write_recovery(&c, "1")?;
    sqlx::query("ALTER TABLE league_feed_state RENAME TO unavailable_feed_state")
        .execute(&db.pool)
        .await?;
    let failed = app.oneshot(request()?).await?;
    assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(!failed.headers().contains_key("x-oteryn-game-data"));
    db.close().await
}

#[tokio::test]
async fn configured_league_flag_controls_routes_and_navigation() -> TestResult {
    use axum::{body::Body, http::Request, http::StatusCode};
    use tower::ServiceExt;

    let enabled = config::enabled();
    let mut registry = oteryn_ui::Registry::default();
    crate::navigation::register(&mut registry);
    let pool = PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
    let app = web::configured_router(pool);
    for lang in ["pl", "en"] {
        let path = format!("/{lang}/league");
        let chrome = registry.chrome(lang, &format!("/{lang}"), oteryn_ui::Account::Anonymous);
        assert_eq!(chrome.entries.iter().any(|link| link.url == path), enabled);
        let response = app
            .clone()
            .oneshot(Request::get(path).body(Body::empty())?)
            .await?;
        assert_eq!(response.status() != StatusCode::NOT_FOUND, enabled);
    }
    Ok(())
}

#[tokio::test]
async fn database_bad_evidence_rolls_back_and_pair_conflict_quarantines() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let league = frozen_league(
        db.pool.clone(),
        Trusted {
            generation: 1,
            complete: NOW,
        },
    );
    let raw = wire("settlement")?;
    let p = payload(&raw, false)?;
    let sig = SigningKey::from_bytes(&[42; 32]).sign(&raw).to_bytes();
    let id = Uuid::now_v7();
    assert!(
        league
            .ingest(delivery(&raw, &p, &[0; 64], id, false), NOW)
            .await
            .is_err()
    );
    let mut bad = delivery(&raw, &p, &sig, id, false);
    bad.recovery_generation = 2;
    assert!(league.ingest(bad, NOW).await.is_err());
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM league_receipts")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 0);
    league
        .ingest(delivery(&raw, &p, &sig, id, false), NOW)
        .await?;
    let altered = String::from_utf8(raw)?
        .replace("\"outcome\":[\"completed\"]", "\"outcome\":[\"timed-out\"]")
        .into_bytes();
    let p = payload(&altered, false)?;
    let sig = SigningKey::from_bytes(&[42; 32]).sign(&altered).to_bytes();
    assert!(matches!(
        league
            .ingest(delivery(&altered, &p, &sig, Uuid::now_v7(), false), NOW)
            .await,
        Err(Error::Conflict)
    ));
    assert!(league.read(NOW).await.is_err());
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM league_audit")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 1);
    db.close().await
}

pub(super) fn real_config(path: &std::path::Path) -> config::Config {
    config::Config {
        authority: "oteryn:game:primary".into(),
        audience: "https://platform.example.test".into(),
        bind: "127.0.0.1:0".into(),
        ca: path.join("unused-ca.der"),
        certificate: path.join("unused-cert.der"),
        private_key: path.join("unused-key.der"),
        client_spki_sha256: format!("sha256:{}", "ab".repeat(32)),
        recovery_file: path.join("recovery.json"),
        requests_per_minute: 120,
    }
}
pub(super) fn write_recovery(c: &config::Config, generation: &str) -> TestResult {
    std::fs::write(
        &c.recovery_file,
        serde_json::to_vec(&config::Recovery {
            source_authority: c.authority.clone(),
            projection_epoch: "3".into(),
            recovery_generation: generation.into(),
        })?,
    )?;
    Ok(())
}
struct Publication {
    path: &'static str,
    body: Vec<u8>,
    meta: Vec<u8>,
    signature: Vec<u8>,
}
fn publication(
    c: &config::Config,
    path: &'static str,
    body: Vec<u8>,
) -> std::result::Result<Publication, Box<dyn std::error::Error>> {
    let meta = serde_json::to_vec(&admission::prepare(c, path, &body, &c.client_spki_sha256)?)?;
    Ok(Publication {
        path,
        body,
        meta,
        signature: c.client_spki_sha256.as_bytes().to_vec(),
    })
}
async fn enqueue_publication(db: &Db, c: &config::Config, p: &Publication) -> Result<bool> {
    runtime::receive(&db.pool, c, p.path, &p.body, &p.meta, &p.signature).await
}
#[tokio::test]
async fn real_authority_worker_enumeration_replay_and_restore() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let c = real_config(dir.path());
    write_recovery(&c, "1")?;
    let mut publications = vec![];
    for name in ["settlement", "tied_guilds_frozen"] {
        let raw = wire(name)?;
        let season = name == "tied_guilds_frozen";
        publications.push(publication(
            &c,
            if season {
                admission::SEASON
            } else {
                admission::EVENT
            },
            raw,
        )?);
    }
    for p in &publications {
        assert!(!enqueue_publication(&db, &c, p).await?);
    }
    let league = League::new(
        db.pool.clone(),
        config::owner_flags(true),
        runtime::GameAuthority::new(c.clone()),
    );
    let job = runtime::FeedJob {
        pool: db.pool.clone(),
    };
    job.run_config(c.clone()).await?;
    assert!(league.read(runtime::now()?).await.is_err());
    for family in ["world_event_outcome", "guild_season"] {
        let clock = runtime::now()?;
        let w = admission::Watermark {
            contract_version: 1,
            operation: "PublishLeagueWatermarkV1".into(),
            source_authority: c.authority.clone(),
            family: family.into(),
            projection_epoch: "3".into(),
            complete_through: clock.to_string(),
            observed_at: clock.to_string(),
        };
        let p = publication(&c, admission::WATERMARK, serde_json::to_vec(&w)?)?;
        enqueue_publication(&db, &c, &p).await?;
    }
    job.run_config(c.clone()).await?;
    assert_eq!(league.read(runtime::now()?).await?.len(), 2);
    for p in &publications {
        assert!(enqueue_publication(&db, &c, p).await?);
    }
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM league_receipts")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(rows, 2);
    let restarted = League::new(
        db.pool.clone(),
        config::owner_flags(true),
        runtime::GameAuthority::new(c.clone()),
    );
    assert_eq!(restarted.read(runtime::now()?).await?.len(), 2);
    let first: admission::Meta = admission::json(&publications[0].meta)?;
    let request_id = schema::id(&first.request_id)?;
    sqlx::query("UPDATE league_feed_inbox SET signature=$2 WHERE request_id=$1")
        .bind(request_id)
        .bind(vec![0u8; 64])
        .execute(&db.pool)
        .await?;
    assert!(restarted.read(runtime::now()?).await.is_err());
    sqlx::query("UPDATE league_feed_inbox SET signature=$2 WHERE request_id=$1")
        .bind(request_id)
        .bind(&publications[0].signature)
        .execute(&db.pool)
        .await?;
    let mut bad = publication(&c, admission::EVENT, publications[0].body.clone())?;
    bad.signature[0] ^= 1;
    assert!(enqueue_publication(&db, &c, &bad).await.is_err());
    assert_eq!(restarted.read(runtime::now()?).await?.len(), 2);
    sqlx::query("UPDATE league_feed_state SET event_complete=$1")
        .bind(runtime::now()?.saturating_sub(30) as i64)
        .execute(&db.pool)
        .await?;
    assert!(league.read(runtime::now()?).await.is_err());
    write_recovery(&c, "2")?;
    assert!(restarted.read(runtime::now()?).await.is_err());
    sqlx::query("UPDATE league_feed_state SET conflicted=true,ready=false")
        .execute(&db.pool)
        .await?;
    sqlx::query("UPDATE league_feed_inbox SET expires_at=$1")
        .bind(runtime::now()? as i64 - 1)
        .execute(&db.pool)
        .await?;
    runtime::Retention {
        pool: db.pool.clone(),
    }
    .run()
    .await?;
    let raw: i64 = sqlx::query_scalar("SELECT count(*) FROM league_feed_inbox")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(raw, 0);
    let control: i64 = sqlx::query_scalar("SELECT count(*) FROM league_feed_requests")
        .fetch_one(&db.pool)
        .await?;
    assert!(control > 0);
    db.close().await
}
#[test]
fn exact_game_wire_admits_only_pinned_identity() -> TestResult {
    let dir = tempfile::tempdir()?;
    let c = real_config(dir.path());
    write_recovery(&c, "1")?;
    for v in vectors()? {
        let raw = v["wire"].as_str().ok_or("wire")?.as_bytes();
        let path = if String::from_utf8_lossy(raw).contains("PublishGuildSeasonV1") {
            admission::SEASON
        } else {
            admission::EVENT
        };
        let meta = admission::prepare(&c, path, raw, &c.client_spki_sha256)?;
        assert!(admission::prepare(&c, path, raw, &format!("sha256:{}", "cd".repeat(32))).is_err());
        admission::authenticate(
            &c,
            path,
            &serde_json::to_vec(&meta)?,
            raw,
            c.client_spki_sha256.as_bytes(),
        )?;
        let malformed = [raw, b" "].concat();
        assert!(admission::prepare(&c, path, &malformed, &c.client_spki_sha256).is_err());
    }
    let raw = wire("settlement")?;
    let mut unknown = c.clone();
    unknown.authority = "oteryn:game:other".into();
    assert!(admission::prepare(&unknown, admission::EVENT, &raw, &c.client_spki_sha256).is_err());
    let changed =
        String::from_utf8(raw)?.replace("\"projection_epoch\":\"3\"", "\"projection_epoch\":\"2\"");
    assert!(matches!(
        admission::prepare(
            &c,
            admission::EVENT,
            changed.as_bytes(),
            &c.client_spki_sha256
        ),
        Err(Error::Conflict)
    ));
    Ok(())
}
#[test]
fn names_follow_nfc_wire_policy_instead_of_ascii_only() -> TestResult {
    let raw = String::from_utf8(wire("tied_guilds_frozen")?)?;
    let unicode = raw.replace("Aldric Guild", "Łowcy Żmij");
    schema::Snapshot::decode(unicode.as_bytes(), true, NOW)?;
    for name in ["A\u{200d}Guild", "A\nGuild", "Z\u{307}mije", "../guild"] {
        let bad = raw.replace("Aldric Guild", name);
        assert!(schema::Snapshot::decode(bad.as_bytes(), true, NOW).is_err());
    }
    Ok(())
}
#[tokio::test]
async fn real_worker_keeps_scheduled_locked_pending_and_refuses_reopening() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let c = real_config(dir.path());
    write_recovery(&c, "1")?;
    let scheduled = String::from_utf8(wire("advance_schedule")?)?;
    let job = runtime::FeedJob {
        pool: db.pool.clone(),
    };
    for raw in [
        scheduled.clone(),
        scheduled
            .replace(
                "\"projection_revision\":\"1\"",
                "\"projection_revision\":\"2\"",
            )
            .replace("\"state\":\"SCHEDULED\"", "\"state\":\"LOCKED\""),
    ] {
        let p = publication(&c, admission::EVENT, raw.into_bytes())?;
        enqueue_publication(&db, &c, &p).await?;
        job.run_config(c.clone()).await?;
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM league_receipts")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 0);
    let reopened = scheduled.replace(
        "\"projection_revision\":\"1\"",
        "\"projection_revision\":\"3\"",
    );
    let p = publication(&c, admission::EVENT, reopened.into_bytes())?;
    enqueue_publication(&db, &c, &p).await?;
    assert!(job.run_config(c.clone()).await.is_err());
    let blocked: bool =
        sqlx::query_scalar("SELECT conflicted FROM league_feed_state WHERE authority=$1")
            .bind(&c.authority)
            .fetch_one(&db.pool)
            .await?;
    assert!(blocked);
    write_recovery(&c, "2")?;
    assert!(matches!(
        admission::authenticate(&c, p.path, &p.meta, &p.body, &p.signature),
        Err(Error::Invalid)
    ));
    let mut forged = p.signature.clone();
    forged[0] ^= 1;
    assert!(!matches!(
        admission::authenticate(&c, p.path, &p.meta, &p.body, &forged),
        Err(Error::Superseded)
    ));
    db.close().await
}
#[test]
fn spki_configuration_is_strict() -> TestResult {
    let hex = "ab".repeat(32);
    assert_eq!(config::normalize_spki(&hex)?, format!("sha256:{hex}"));
    assert_eq!(
        config::normalize_spki(&format!("sha256:{hex}"))?,
        format!("sha256:{hex}")
    );
    for bad in ["AB".repeat(32), "sha256:aa".into(), "unknown:abcd".into()] {
        assert!(config::normalize_spki(&bad).is_err());
    }
    Ok(())
}

#[tokio::test]
async fn watermarks_do_not_enable_an_epoch_with_unknown_retained_subjects() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let c = real_config(dir.path());
    write_recovery(&c, "1")?;
    let job = runtime::FeedJob {
        pool: db.pool.clone(),
    };
    let initial = publication(&c, admission::EVENT, wire("settlement")?)?;
    enqueue_publication(&db, &c, &initial).await?;
    job.run_config(c.clone()).await?;
    std::fs::write(
        &c.recovery_file,
        serde_json::to_vec(&config::Recovery {
            source_authority: c.authority.clone(),
            projection_epoch: "4".into(),
            recovery_generation: "1".into(),
        })?,
    )?;
    let league = League::new(
        db.pool.clone(),
        flags(),
        runtime::GameAuthority::new(c.clone()),
    );
    for family in ["world_event_outcome", "guild_season"] {
        let clock = runtime::now()?;
        let watermark = admission::Watermark {
            contract_version: 1,
            operation: "PublishLeagueWatermarkV1".into(),
            source_authority: c.authority.clone(),
            family: family.into(),
            projection_epoch: "4".into(),
            complete_through: clock.to_string(),
            observed_at: clock.to_string(),
        };
        let p = publication(&c, admission::WATERMARK, serde_json::to_vec(&watermark)?)?;
        enqueue_publication(&db, &c, &p).await?;
    }
    job.run_config(c.clone()).await?;
    assert!(league.read(runtime::now()?).await.is_err());
    assert!(matches!(
        enqueue_publication(&db, &c, &initial).await,
        Err(Error::Conflict)
    ));
    let replacement = String::from_utf8(initial.body)?
        .replace("\"projection_epoch\":\"3\"", "\"projection_epoch\":\"4\"");
    let p = publication(&c, admission::EVENT, replacement.into_bytes())?;
    enqueue_publication(&db, &c, &p).await?;
    job.run_config(c.clone()).await?;
    assert_eq!(league.read(runtime::now()?).await?.len(), 1);
    write_recovery(&c, "1")?; // A rolled-back operator file cannot lower the database fence.
    let replay = publication(&c, admission::EVENT, wire("settlement")?)?;
    assert!(matches!(
        enqueue_publication(&db, &c, &replay).await,
        Err(Error::Conflict)
    ));
    db.close().await
}

#[tokio::test]
async fn equal_pair_conflict_in_nonterminal_game_snapshot_quarantines_feed() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let c = real_config(dir.path());
    write_recovery(&c, "1")?;
    let job = runtime::FeedJob {
        pool: db.pool.clone(),
    };
    let raw = wire("advance_schedule")?;
    let first = publication(&c, admission::EVENT, raw.clone())?;
    enqueue_publication(&db, &c, &first).await?;
    job.run_config(c.clone()).await?;
    let changed =
        String::from_utf8(raw)?.replace("\"state\":\"SCHEDULED\"", "\"state\":\"LOCKED\"");
    let second = publication(&c, admission::EVENT, changed.into_bytes())?;
    enqueue_publication(&db, &c, &second).await?;
    assert!(job.run_config(c.clone()).await.is_err());
    assert!(matches!(
        enqueue_publication(&db, &c, &second).await,
        Err(Error::Conflict)
    ));
    db.close().await
}

async fn advance_watermarks(db: &Db, c: &config::Config, epoch: &str) -> TestResult {
    for family in ["world_event_outcome", "guild_season"] {
        let clock = runtime::now()?.to_string();
        let w = admission::Watermark {
            contract_version: 1,
            operation: "PublishLeagueWatermarkV1".into(),
            source_authority: c.authority.clone(),
            family: family.into(),
            projection_epoch: epoch.into(),
            complete_through: clock.clone(),
            observed_at: clock,
        };
        enqueue_publication(
            db,
            c,
            &publication(c, admission::WATERMARK, serde_json::to_vec(&w)?)?,
        )
        .await?;
    }
    runtime::FeedJob {
        pool: db.pool.clone(),
    }
    .run_config(c.clone())
    .await?;
    Ok(())
}

#[tokio::test]
async fn postgres_withdrawal_replay_and_new_epoch_revision_one() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let started = std::time::Instant::now();
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let c = real_config(dir.path());
    write_recovery(&c, "1")?;
    let job = runtime::FeedJob {
        pool: db.pool.clone(),
    };
    for (path, name) in [
        (admission::EVENT, "settlement"),
        (admission::SEASON, "tied_guilds_frozen"),
    ] {
        enqueue_publication(&db, &c, &publication(&c, path, wire(name)?)?).await?;
    }
    job.run_config(c.clone()).await?;
    for (path, name) in [
        (admission::EVENT, "settlement"),
        (admission::SEASON, "tied_guilds_frozen"),
    ] {
        let s = schema::Snapshot::decode(&wire(name)?, path == admission::SEASON, runtime::now()?)?;
        let body = match s {
            schema::Snapshot::Event(mut e) => {
                e.event.clear();
                e.projection_revision = "3".into();
                serde_json::to_vec(&e)?
            }
            schema::Snapshot::Season(mut e) => {
                e.season.clear();
                e.projection_revision = "3".into();
                serde_json::to_vec(&e)?
            }
        };
        enqueue_publication(&db, &c, &publication(&c, path, body)?).await?;
    }
    // A failed acknowledgement must roll back the withdrawal projection too.
    sqlx::raw_sql("CREATE FUNCTION reject_withdrawal_ack() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.state='done' THEN RAISE EXCEPTION 'synthetic acknowledgement failure'; END IF; RETURN NEW; END $$; CREATE TRIGGER reject_withdrawal_ack BEFORE UPDATE ON league_feed_requests FOR EACH ROW EXECUTE FUNCTION reject_withdrawal_ack();").execute(&db.pool).await?;
    job.run_config(c.clone()).await?;
    let committed: i64 =
        sqlx::query_scalar("SELECT count(*) FROM league_feed_withdrawals WHERE withdrawn")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(committed, 0);
    let revisions: Vec<String> = sqlx::query_scalar("SELECT revision::text FROM league_subjects")
        .fetch_all(&db.pool)
        .await?;
    assert!(revisions.iter().all(|r| r == "2"));
    sqlx::query("DROP TRIGGER reject_withdrawal_ack ON league_feed_requests")
        .execute(&db.pool)
        .await?;
    job.run_config(c.clone()).await?;
    // Restore only committed withdrawals to pending, as after the old crash window.
    sqlx::query("UPDATE league_feed_inbox SET state='pending' WHERE convert_from(body,'UTF8')::jsonb->'event'='[]'::jsonb OR convert_from(body,'UTF8')::jsonb->'season'='[]'::jsonb").execute(&db.pool).await?;
    sqlx::query("UPDATE league_feed_requests SET state='pending' WHERE request_id IN (SELECT request_id FROM league_feed_inbox WHERE state='pending')").execute(&db.pool).await?;
    job.run_config(c.clone()).await?;
    advance_watermarks(&db, &c, "3").await?;
    let league = League::new(
        db.pool.clone(),
        flags(),
        runtime::GameAuthority::new(c.clone()),
    );
    assert!(league.read(runtime::now()?).await?.is_empty());
    let pending: i64 =
        sqlx::query_scalar("SELECT count(*) FROM league_feed_inbox WHERE state<>'done'")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(pending, 0);
    let recovery = config::Recovery {
        source_authority: c.authority.clone(),
        projection_epoch: "4".into(),
        recovery_generation: "2".into(),
    };
    std::fs::write(&c.recovery_file, serde_json::to_vec(&recovery)?)?;
    for (path, name) in [
        (admission::EVENT, "settlement"),
        (admission::SEASON, "tied_guilds_frozen"),
    ] {
        let text = String::from_utf8(wire(name)?)?
            .replace("\"projection_epoch\":\"3\"", "\"projection_epoch\":\"4\"")
            .replace(
                "\"projection_revision\":\"2\"",
                "\"projection_revision\":\"1\"",
            );
        let s =
            schema::Snapshot::decode(text.as_bytes(), path == admission::SEASON, runtime::now()?)?;
        let body = match s {
            schema::Snapshot::Event(mut e) => {
                e.event.clear();
                serde_json::to_vec(&e)?
            }
            schema::Snapshot::Season(mut e) => {
                e.season.clear();
                serde_json::to_vec(&e)?
            }
        };
        enqueue_publication(&db, &c, &publication(&c, path, body)?).await?;
    }
    job.run_config(c.clone()).await?;
    advance_watermarks(&db, &c, "4").await?;
    assert!(league.read(runtime::now()?).await?.is_empty());
    db.close().await?;
    eprintln!(
        "postgres_withdrawal_replay_and_new_epoch_revision_one duration={:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn postgres_refresh_and_generation_recovery_preserve_serving_evidence() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let c = real_config(dir.path());
    write_recovery(&c, "1")?;
    let league = League::new(
        db.pool.clone(),
        flags(),
        runtime::GameAuthority::new(c.clone()),
    );
    for generation in ["1", "2"] {
        write_recovery(&c, generation)?;
        for refresh in [false, true] {
            for (path, name) in [
                (admission::EVENT, "settlement"),
                (admission::SEASON, "tied_guilds_frozen"),
            ] {
                let raw = String::from_utf8(wire(name)?)?;
                let raw = if refresh {
                    raw.replace(
                        "\"source_observed_at\":\"1790000200\"",
                        "\"source_observed_at\":\"1790000201\"",
                    )
                } else {
                    raw
                };
                enqueue_publication(&db, &c, &publication(&c, path, raw.into_bytes())?).await?;
            }
            advance_watermarks(&db, &c, "3").await?;
            assert_eq!(league.read(runtime::now()?).await?.len(), 2);
            use tower::ServiceExt;
            let app = web::router(League::new(
                db.pool.clone(),
                flags(),
                runtime::GameAuthority::new(c.clone()),
            ));
            for lang in ["pl", "en"] {
                let response = app
                    .clone()
                    .oneshot(
                        axum::http::Request::builder()
                            .uri(format!("/{lang}/league"))
                            .body(axum::body::Body::empty())?,
                    )
                    .await?;
                assert_eq!(response.status(), axum::http::StatusCode::OK);
            }
        }
    }
    let audits: i64 = sqlx::query_scalar("SELECT count(*) FROM league_audit")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(audits, 2);
    db.close().await
}

#[tokio::test]
async fn postgres_queued_old_fences_retire_without_quarantine() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let started = std::time::Instant::now();
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let c = real_config(dir.path());
    write_recovery(&c, "1")?;
    let job = runtime::FeedJob {
        pool: db.pool.clone(),
    };
    for (stage, (epoch, generation)) in [("3", "1"), ("4", "1"), ("4", "2")].into_iter().enumerate()
    {
        std::fs::write(
            &c.recovery_file,
            serde_json::to_vec(&config::Recovery {
                source_authority: c.authority.clone(),
                projection_epoch: epoch.into(),
                recovery_generation: generation.into(),
            })?,
        )?;
        for (path, name) in [
            (admission::EVENT, "settlement"),
            (admission::SEASON, "tied_guilds_frozen"),
        ] {
            let raw = String::from_utf8(wire(name)?)?.replace(
                "\"projection_epoch\":\"3\"",
                &format!("\"projection_epoch\":\"{epoch}\""),
            );
            enqueue_publication(&db, &c, &publication(&c, path, raw.into_bytes())?).await?;
        }
        // Leave publications and watermarks pending across both fence advances.
        for family in ["world_event_outcome", "guild_season"] {
            let clock = runtime::now()?.to_string();
            let w = admission::Watermark {
                contract_version: 1,
                operation: "PublishLeagueWatermarkV1".into(),
                source_authority: c.authority.clone(),
                family: family.into(),
                projection_epoch: epoch.into(),
                complete_through: clock.clone(),
                observed_at: clock,
            };
            enqueue_publication(
                &db,
                &c,
                &publication(&c, admission::WATERMARK, serde_json::to_vec(&w)?)?,
            )
            .await?;
        }
        if stage > 0 {
            job.run_config(c.clone()).await?;
            let league = League::new(
                db.pool.clone(),
                flags(),
                runtime::GameAuthority::new(c.clone()),
            );
            assert_eq!(league.read(runtime::now()?).await?.len(), 2);
            // Queue another old-generation observation before advancing again.
            if stage == 1 {
                let raw = String::from_utf8(wire("settlement")?)?
                    .replace("\"projection_epoch\":\"3\"", "\"projection_epoch\":\"4\"")
                    .replace(
                        "\"source_observed_at\":\"1790000200\"",
                        "\"source_observed_at\":\"1790000201\"",
                    );
                enqueue_publication(
                    &db,
                    &c,
                    &publication(&c, admission::EVENT, raw.into_bytes())?,
                )
                .await?;
            }
        }
    }
    let refused: i64 =
        sqlx::query_scalar("SELECT count(*) FROM league_feed_inbox WHERE state<>'done'")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(refused, 0);
    db.close().await?;
    eprintln!(
        "postgres_queued_old_fences_retire_without_quarantine duration={:?}",
        started.elapsed()
    );
    Ok(())
}

#[derive(Debug)]
struct CountedAuthority(std::sync::Arc<std::sync::atomic::AtomicUsize>);
impl Authority for CountedAuthority {
    async fn fence(&self, _: &mut Transaction<'_, Postgres>, _: u64) -> Result<Fence> {
        Ok(Fence {
            epoch: 3,
            recovery_generation: 1,
            complete_through: NOW,
        })
    }
    async fn verify(
        &self,
        _: &mut Transaction<'_, Postgres>,
        d: &Delivery<'_>,
        _: &schema::Snapshot,
    ) -> Result<()> {
        verify_ed25519(
            SigningKey::from_bytes(&[42; 32]).verifying_key().as_bytes(),
            d.wire,
            d.signature,
        )
    }
    async fn verify_served(
        &self,
        _: &mut Transaction<'_, Postgres>,
        _: &schema::Snapshot,
        _: &[u8],
    ) -> Result<()> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}
#[tokio::test]
async fn postgres_serving_projection_bounds_rows_bytes_and_verification() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let league = frozen_league(db.pool.clone(), CountedAuthority(count.clone()));
    let mut last = Uuid::nil();
    let mut wire_size = 0;
    for _ in 0..(128 + 135) {
        let raw = String::from_utf8(wire("settlement")?)?
            .replace(
                "0192a000-0000-7000-8000-000000000040",
                &Uuid::now_v7().to_string(),
            )
            .replace(
                "0192a000-0000-7000-8000-000000000041",
                &Uuid::now_v7().to_string(),
            )
            .into_bytes();
        last = schema::id(schema::Snapshot::decode(&raw, false, NOW)?.subject())?;
        wire_size = raw.len();
        let p = payload(&raw, false)?;
        league
            .ingest(
                delivery(
                    &raw,
                    &p,
                    &SigningKey::from_bytes(&[42; 32]).sign(&raw).to_bytes(),
                    Uuid::now_v7(),
                    false,
                ),
                NOW,
            )
            .await?;
    }
    let rows = league.read(NOW).await?;
    assert_eq!(rows.len(), 128);
    assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 128);
    let bytes: usize = rows
        .iter()
        .map(|s| match s {
            schema::Snapshot::Event(e) => serde_json::to_vec(e).map(|v| v.len()),
            schema::Snapshot::Season(e) => serde_json::to_vec(e).map(|v| v.len()),
        })
        .collect::<std::result::Result<Vec<_>, _>>()?
        .iter()
        .sum();
    assert!(bytes <= 128 * wire_size);
    count.store(0, std::sync::atomic::Ordering::SeqCst);
    use tower::ServiceExt;
    let app = web::router(frozen_league(
        db.pool.clone(),
        CountedAuthority(count.clone()),
    ));
    let response = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/en/league")
                .body(axum::body::Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let page = axum::body::to_bytes(response.into_body(), 2 * 1024 * 1024).await?;
    assert!(page.len() <= 128 * wire_size * 4 + 65536);
    assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 128);
    // An incomplete subject outside the served slice must still refuse the feed.
    sqlx::query("UPDATE league_subjects SET quarantined=true WHERE subject_id=$1")
        .bind(last)
        .execute(&db.pool)
        .await?;
    assert!(league.read(NOW).await.is_err());
    // Cleanup also has a bounded batch when all retained admission evidence expires.
    league.expire(NOW + 90 * 86400).await?;
    let retained: i64 = sqlx::query_scalar("SELECT count(*) FROM league_audit")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(retained, 7);
    league.expire(NOW + 90 * 86400).await?;
    let retained: i64 = sqlx::query_scalar("SELECT count(*) FROM league_audit")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(retained, 0);
    db.close().await
}

#[tokio::test]
async fn postgres_league_lock_contention_has_a_deadline_and_releases_pool() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let league = frozen_league(db.pool.clone(), CountedAuthority(Default::default()));
    let mut blocker = db.pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock('league_subjects'::regclass::oid::int, 94000003)")
        .execute(&mut *blocker)
        .await?;
    let started = std::time::Instant::now();
    let mut requests = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let pool = db.pool.clone();
        requests.spawn(async move {
            frozen_league(pool, CountedAuthority(Default::default()))
                .read(NOW)
                .await
        });
    }
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while let Some(result) = requests.join_next().await {
            assert!(result?.is_err());
        }
        Ok::<(), tokio::task::JoinError>(())
    })
    .await??;
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
    let dir = tempfile::tempdir()?;
    let c = real_config(dir.path());
    write_recovery(&c, "1")?;
    let p = publication(&c, admission::EVENT, wire("settlement")?)?;
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            enqueue_publication(&db, &c, &p)
        )
        .await?
        .is_err()
    );
    blocker.rollback().await?;
    assert!(league.read(NOW).await?.is_empty());
    db.close().await
}

async fn with_overlapping_league_reads<T>(
    db: &Db,
    app: &axum::Router,
    publish: impl Future<Output = T>,
) -> std::result::Result<T, Box<dyn std::error::Error>> {
    use axum::{body::Body, http::Request, http::StatusCode};
    use std::time::Duration;
    use tower::ServiceExt;

    let mut blocker = db.admin.begin().await?;
    // Pause both GETs after they have taken the shared advisory fence.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "LOCK TABLE {}.league_feed_state IN ACCESS EXCLUSIVE MODE",
        db.schema
    )))
    .execute(&mut *blocker)
    .await?;
    let drive_publication = async {
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let readers: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pg_locks WHERE locktype='relation'
                     AND mode='RowShareLock' AND NOT granted
                     AND pg_backend_pid()=ANY(pg_blocking_pids(pid))",
                )
                .fetch_one(&mut *blocker)
                .await?;
                if readers == 2 {
                    return Ok::<_, sqlx::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await??;
        let release = async {
            // Keep the shared fence held longer than the original writer budget.
            tokio::time::sleep(Duration::from_millis(150)).await;
            blocker.rollback().await
        };
        let (result, released) = tokio::join!(publish, release);
        released?;
        Ok::<_, Box<dyn std::error::Error>>(result)
    };
    let (pl, en, result) = tokio::join!(
        app.clone()
            .oneshot(Request::get("/pl/league").body(Body::empty())?),
        app.clone()
            .oneshot(Request::get("/en/league").body(Body::empty())?),
        drive_publication,
    );
    assert_eq!(pl?.status(), StatusCode::OK);
    assert_eq!(en?.status(), StatusCode::OK);
    result
}

#[tokio::test]
async fn postgres_league_publication_drains_overlapping_browser_reads() -> TestResult {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use std::time::Duration;
    use tower::ServiceExt;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Db::new().await?.ok_or("PostgreSQL required")?;
    let dir = tempfile::tempdir()?;
    let c = real_config(dir.path());
    write_recovery(&c, "1")?;
    let ingress = c.clone().shared_private_router(db.pool.clone())?;
    let job = runtime::FeedJob {
        pool: db.pool.clone(),
    };
    let observed = runtime::now()?.saturating_sub(60).to_string();
    for (path, name) in [
        (admission::EVENT, "settlement"),
        (admission::SEASON, "tied_guilds_frozen"),
    ] {
        let raw = wire(name)?;
        let body = match schema::Snapshot::decode(&raw, path == admission::SEASON, NOW)? {
            schema::Snapshot::Event(mut snapshot) => {
                snapshot.source_observed_at.clone_from(&observed);
                serde_json::to_vec(&snapshot)?
            }
            schema::Snapshot::Season(mut snapshot) => {
                snapshot.source_observed_at.clone_from(&observed);
                serde_json::to_vec(&snapshot)?
            }
        };
        let p = publication(&c, path, body)?;
        assert!(!enqueue_publication(&db, &c, &p).await?);
    }
    job.run_config(c.clone()).await?;
    advance_watermarks(&db, &c, "3").await?;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let clock = runtime::now()?;
    let body = serde_json::to_vec(&admission::Watermark {
        contract_version: 1,
        operation: "PublishLeagueWatermarkV1".into(),
        source_authority: c.authority.clone(),
        family: "world_event_outcome".into(),
        projection_epoch: "3".into(),
        complete_through: clock.to_string(),
        observed_at: clock.to_string(),
    })?;
    let id = admission::receipt(admission::WATERMARK, &body, "1");
    let request = |pin| {
        Request::post(admission::WATERMARK)
            .extension(config::VerifiedPublisher::from_verified_tls13_http11(pin))
            .body(Body::from(body.clone()))
    };
    let receipt = || async {
        sqlx::query_scalar::<_, String>(
            "SELECT state FROM league_feed_requests WHERE request_id=$1",
        )
        .bind(id)
        .fetch_optional(&db.pool)
        .await
    };
    assert_eq!(
        ingress.clone().oneshot(request([0; 32])?).await?.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(receipt().await?, None);
    let browser = || {
        web::router(League::new(
            db.pool.clone(),
            flags(),
            runtime::GameAuthority::new(c.clone()),
        ))
    };
    let pin = c.client_spki_pin()?;
    let response =
        with_overlapping_league_reads(&db, &browser(), ingress.clone().oneshot(request(pin)?))
            .await??;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        receipt().await?.as_deref(),
        Some("pending"),
        "ingress must durably enqueue the watermark behind the readers"
    );

    let worker_pool = db
        .pool
        .options()
        .clone()
        .connect_with(db.pool.connect_options().as_ref().clone())
        .await?;
    let restarted_worker = runtime::FeedJob {
        pool: worker_pool.clone(),
    };
    with_overlapping_league_reads(&db, &browser(), restarted_worker.run_config(c.clone()))
        .await??;
    worker_pool.close().await;
    assert_eq!(receipt().await?.as_deref(), Some("done"));
    let (complete, ready): (i64, bool) =
        sqlx::query_as("SELECT event_complete, ready FROM league_feed_state WHERE authority=$1")
            .bind(&c.authority)
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(complete, i64::try_from(clock)?);
    assert!(ready);
    let response =
        with_overlapping_league_reads(&db, &browser(), ingress.oneshot(request(pin)?)).await??;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        to_bytes(response.into_body(), 256).await?.as_ref(),
        br#"{"contract_version":1,"result":"accepted"}"#
    );
    for lang in ["pl", "en"] {
        let response = browser()
            .oneshot(Request::get(format!("/{lang}/league")).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 100_000).await?.to_vec())?;
        assert!(html.contains(&format!("lang=\"{lang}\"")));
        assert!(html.contains("data-event="));
        assert!(html.contains("<table>"));
    }
    db.close().await
}

async fn block_publication(db: &Db) -> Result<Transaction<'_, Postgres>> {
    let mut writer = db.admin.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1::regclass::oid::int, 94000003)")
        .bind(format!("{}.league_subjects", db.schema))
        .execute(&mut *writer)
        .await?;
    Ok(writer)
}

async fn wait_for_league_readers(writer: &mut Transaction<'_, Postgres>, count: i64) -> TestResult {
    use std::time::Duration;

    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_locks WHERE locktype='advisory'
                 AND mode='ShareLock' AND NOT granted AND pg_backend_pid()=ANY(pg_blocking_pids(pid))",
            )
            .fetch_one(&mut **writer)
            .await?;
            if waiting == count {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn postgres_league_browser_waits_for_brief_publication() -> TestResult {
    use axum::{body::Body, http::Request, http::StatusCode};
    use std::time::Duration;
    use tower::ServiceExt;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Db::new().await?.ok_or("PostgreSQL required")?;
    let app = web::router(frozen_league(
        db.pool.clone(),
        Trusted {
            generation: 1,
            complete: NOW,
        },
    ));
    let mut writer = block_publication(&db).await?;
    let release = async {
        let waiting = wait_for_league_readers(&mut writer, 1).await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        writer.rollback().await?;
        waiting
    };
    let request = Request::get("/en/league").body(Body::empty())?;
    let (response, released) = tokio::join!(app.oneshot(request), release);
    released?;
    db.close().await?;
    assert_eq!(response?.status(), StatusCode::OK);
    Ok(())
}

#[tokio::test]
async fn postgres_prediction_waits_for_publication_and_rechecks_deadline() -> TestResult {
    use axum::{
        body::{Body, to_bytes},
        extract::ConnectInfo,
        http::{Request, StatusCode, header},
    };
    use oteryn_identity::export::{ExportConfig, stream_download};
    use oteryn_web::session::COOKIE_NAME;
    use std::time::Duration;
    use tower::ServiceExt;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Db::new().await?.ok_or("PostgreSQL required")?;
    let dir = tempfile::tempdir()?;
    let c = real_config(dir.path());
    write_recovery(&c, "1")?;
    let app = || {
        web::router(League::new(
            db.pool.clone(),
            flags(),
            runtime::GameAuthority::new(c.clone()),
        ))
    };
    let browser = app();
    let accounts: Vec<Uuid> = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
         VALUES ('predictor@example.invalid','unused','active',now(),'en'),
                ('other@example.invalid','unused','active',now(),'pl'),
                ('late@example.invalid','unused','active',now(),'pl') RETURNING id",
    )
    .fetch_all(&db.pool)
    .await?;
    let [player, other, late_player] = accounts.as_slice() else {
        return Err("expected three accounts".into());
    };
    let token = "a".repeat(64);
    let other_token = "b".repeat(64);
    let csrf = "c".repeat(64);
    let late_token = "d".repeat(64);
    for (account, token) in [
        (player, &token),
        (other, &other_token),
        (late_player, &late_token),
    ] {
        sqlx::query(
            "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,sudo_until,authorization_generation)
             VALUES ($1,$2,$3,'test browser',now()+interval '1 hour',now()+interval '1 day',now()+interval '5 minutes',(SELECT native_security_generation FROM accounts WHERE id=$2))",
        )
        .bind(Sha256::digest(token.as_bytes()).to_vec())
        .bind(account)
        .bind(&csrf)
        .execute(&db.pool)
        .await?;
    }

    let now = runtime::now()?;
    let cutoff = now + 6;
    let schema::Snapshot::Event(mut snapshot) =
        schema::Snapshot::decode(&wire("advance_schedule")?, false, now)?
    else {
        return Err("missing scheduled event".into());
    };
    snapshot.source_observed_at = now.to_string();
    snapshot.event[0].lock_at = (cutoff + 1).to_string();
    snapshot.event[0].scheduled_start = (cutoff + 2).to_string();
    snapshot.event[0].scheduled_end = (cutoff + 3).to_string();
    let schedule = publication(&c, admission::EVENT, serde_json::to_vec(&snapshot)?)?;
    enqueue_publication(&db, &c, &schedule).await?;
    advance_watermarks(&db, &c, "3").await?;
    let post = |lang: &str, token: &str, csrf: &str, revision: &str, choice: &str| {
        Request::post(format!("/{lang}/league/prediction"))
            .extension(ConnectInfo(std::net::SocketAddr::from(([192, 0, 2, 1], 1234))))
            .header(header::COOKIE, format!("{COOKIE_NAME}={token}"))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "_csrf={csrf}&world={}&event={}&epoch=3&generation=1&revision={revision}&choice={choice}",
                snapshot.world_id, snapshot.event_id
            )))
    };
    for (submitted_csrf, revision, choice, status) in [
        ("invalid", "1", "completed", StatusCode::FORBIDDEN),
        (&csrf, "01", "completed", StatusCode::UNPROCESSABLE_ENTITY),
        (&csrf, "1", "unknown", StatusCode::UNPROCESSABLE_ENTITY),
        (&csrf, "2", "completed", StatusCode::CONFLICT),
    ] {
        let request = post("en", &token, submitted_csrf, revision, choice)?;
        assert_eq!(browser.clone().oneshot(request).await?.status(), status);
    }
    let count = || {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM league_predictions").fetch_one(&db.pool)
    };
    assert_eq!(count().await?, 0);
    sqlx::query(
        "INSERT INTO league_predictions(account_id,authority,world_id,event_id,choice,expires_at)
         VALUES ($1,$2,$3,$4,'completed',1)",
    )
    .bind(player)
    .bind(&snapshot.source_authority)
    .bind(schema::id(&snapshot.world_id)?)
    .bind(Uuid::now_v7())
    .execute(&db.pool)
    .await?;

    let writer = block_publication(&db).await?;
    let request = post("en", &token, &csrf, "1", "completed")?;
    let response =
        tokio::time::timeout(Duration::from_secs(1), browser.clone().oneshot(request)).await??;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    writer.rollback().await?;
    assert_eq!(count().await?, 1);

    for (lang, token, choice) in [
        ("en", &token, "completed"),
        ("pl", &other_token, "timed-out"),
    ] {
        let mut writer = block_publication(&db).await?;
        let request = post(lang, token, &csrf, "1", choice)?;
        let release = async {
            let waiting = wait_for_league_readers(&mut writer, 1).await;
            tokio::time::sleep(Duration::from_millis(150)).await;
            writer.rollback().await?;
            waiting
        };
        let (response, released) = tokio::join!(browser.clone().oneshot(request), release);
        released?;
        let response = response?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers()[header::LOCATION],
            format!("/{lang}/league")
        );
    }
    assert_eq!(count().await?, 3);
    runtime::Retention {
        pool: db.pool.clone(),
    }
    .run()
    .await?;

    let replay = post("en", &token, &csrf, "1", "timed-out")?;
    assert_eq!(
        browser.oneshot(replay).await?.status(),
        StatusCode::CONFLICT
    );
    let restarted = app();
    for (lang, token, choice) in [
        ("en", &token, "completed"),
        ("pl", &other_token, "timed-out"),
    ] {
        let response = restarted
            .clone()
            .oneshot(
                Request::get(format!("/{lang}/league"))
                    .header(header::COOKIE, format!("{COOKIE_NAME}={token}"))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(response.into_body(), 65536).await?.to_vec())?;
        assert!(html.contains(&format!("lang=\"{lang}\"")));
        assert!(html.contains("data-prediction-choice"));
        assert!(html.contains(choice));
        assert!(!html.contains("/league/prediction"));
    }
    let body = stream_download(&db.pool, &ExportConfig { enabled: true }, &token)
        .await
        .map_err(|status| format!("owner export returned {status}"))?;
    let export: serde_json::Value = serde_json::from_slice(&to_bytes(body, 1024 * 1024).await?)?;
    assert_eq!(
        export["league_predictions"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(
        export["league_predictions"][0]["event_id"],
        snapshot.event_id
    );
    assert_eq!(export["league_predictions"][0]["choice"], "completed");

    // Have a player without a saved choice enter the fence just before the cutoff.
    let mut writer = block_publication(&db).await?;
    let cutoff_ms = i128::from(cutoff) * 1000;
    let now_ms = || {
        time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000
            - i128::from(clock_shift()) * 1000
    };
    tokio::time::sleep(Duration::from_millis(u64::try_from(
        cutoff_ms - 100 - now_ms(),
    )?))
    .await;
    let release = async {
        wait_for_league_readers(&mut writer, 1).await?;
        assert!(now_ms() < cutoff_ms);
        tokio::time::sleep(Duration::from_millis(150)).await;
        writer.commit().await?;
        assert!(now_ms() >= cutoff_ms);
        Ok::<(), Box<dyn std::error::Error>>(())
    };
    let late = post("pl", &late_token, &csrf, "1", "completed")?;
    let (response, released) = tokio::join!(restarted.oneshot(late), release);
    released?;
    assert_eq!(response?.status(), StatusCode::CONFLICT);
    assert_eq!(count().await?, 2);
    db.close().await
}

#[tokio::test]
async fn postgres_league_browser_waits_for_read_slot() -> TestResult {
    use axum::{body::Body, http::Request, http::StatusCode};
    use std::time::Duration;
    use tower::ServiceExt;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Db::new().await?.ok_or("PostgreSQL required")?;
    let app = web::router(
        frozen_league(
            db.pool.clone(),
            Trusted {
                generation: 1,
                complete: NOW,
            },
        )
        // Keep the four active requests waiting while we exercise admission.
        .with_read_lock_timeout("1500ms"),
    );
    let request = || Request::get("/en/league").body(Body::empty());
    let mut writer = block_publication(&db).await?;
    let mut active = tokio::task::JoinSet::new();
    for _ in 0..4 {
        active.spawn(app.clone().oneshot(request()?));
    }
    wait_for_league_readers(&mut writer, 4).await?;
    let saturated =
        tokio::time::timeout(Duration::from_secs(1), app.clone().oneshot(request()?)).await??;
    assert_eq!(saturated.status(), StatusCode::SERVICE_UNAVAILABLE);

    let release = async {
        tokio::time::sleep(Duration::from_millis(25)).await;
        writer.rollback().await
    };
    let (queued, released) = tokio::join!(app.oneshot(request()?), release);
    released?;
    while let Some(response) = active.join_next().await {
        assert_eq!(response??.status(), StatusCode::OK);
    }
    db.close().await?;
    assert_eq!(queued?.status(), StatusCode::OK);
    Ok(())
}

#[tokio::test]
async fn postgres_league_empty_samples_preserve_stale_feed_unavailable() -> TestResult {
    use axum::{body::Body, body::to_bytes, http::Request, http::StatusCode};
    use tower::ServiceExt;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let app = |complete, sample| {
        web::public_router(
            frozen_league(
                db.pool.clone(),
                Trusted {
                    generation: 1,
                    complete,
                },
            ),
            || NOW as i64,
            sample,
        )
    };
    let request = || Request::builder().uri("/en/league").body(Body::empty());
    let fresh = app(NOW, true).oneshot(request()?).await?;
    let stale = app(NOW - 30, true);
    let empty = stale.clone().oneshot(request()?).await?;

    seed_sample_standings(&db.pool, NOW).await?;

    let populated = stale.oneshot(request()?).await?;
    let disabled = app(NOW - 30, false).oneshot(request()?).await?;
    db.close().await?;

    assert_eq!(fresh.status(), StatusCode::OK);
    assert_eq!(empty.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(disabled.status(), StatusCode::SERVICE_UNAVAILABLE);
    // Samples stay visible and labeled, but never report the stale feed as ready.
    assert_eq!(populated.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = to_bytes(populated.into_body(), 64 * 1024).await?;
    let body = std::str::from_utf8(&body)?;
    assert!(body.contains("Aldric Guild"));
    assert!(body.contains("Sample standings"));
    assert!(body.contains("Authoritative results are currently unavailable."));
    assert!(!body.contains("data-event="));
    Ok(())
}

async fn seed_sample_standings(pool: &PgPool, finalized_at: u64) -> TestResult {
    let schema::Snapshot::Season(mut season) =
        schema::Snapshot::decode(&wire("tied_guilds_frozen")?, true, NOW)?
    else {
        return Err("missing frozen guild standings fixture".into());
    };
    season.source_authority = "staging-sample".into();
    let wire = serde_json::to_vec(&season)?;
    sqlx::query(
        "INSERT INTO league_subjects
         (authority, family, world_id, subject_id, epoch, revision, recovery_generation,
          wire, content_hash, record_hash, final_state, finalized_at)
         VALUES ('staging-sample', 'guild_season', $1, $2, $3::numeric, $4::numeric,
                 1, $5, $6, $7, true, $8)",
    )
    .bind(schema::id(&season.world_id)?)
    .bind(schema::id(&season.season_id)?)
    .bind(&season.projection_epoch)
    .bind(&season.projection_revision)
    .bind(&wire)
    .bind(schema::hash(&wire))
    .bind(schema::hash(&schema::Snapshot::Season(season).record()?))
    .bind(i64::try_from(finalized_at)?)
    .execute(pool)
    .await?;
    Ok(())
}

#[test]
fn league_navigation_follows_feature_flag() {
    let mut navigation = oteryn_ui::Registry::default();
    crate::navigation::register(&mut navigation);
    for lang in ["en", "pl"] {
        let chrome = navigation.chrome(lang, "/", oteryn_ui::Account::Anonymous);
        let path = format!("/{lang}/league");
        assert_eq!(
            chrome.entries.iter().any(|link| link.url == path),
            config::enabled(),
        );
    }
}

#[tokio::test]
async fn postgres_retained_samples_do_not_block_verified_league_routes() -> TestResult {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode, header},
    };
    use oteryn_identity::export::{ExportConfig, stream_download};
    use tower::ServiceExt;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let c = real_config(dir.path());
    write_recovery(&c, "1")?;
    let now = runtime::now()?;
    seed_sample_standings(&db.pool, now - 86400).await?;
    let schema::Snapshot::Season(mut season) =
        schema::Snapshot::decode(&wire("tied_guilds_frozen")?, true, now)?
    else {
        return Err("missing guild standings fixture".into());
    };
    season.source_observed_at = now.to_string();
    season.season[0].standings[0].guild_name = "Verified Game Guild".into();
    season.season[0].standings[1].guild_name = "Other Game Guild".into();
    let season = publication(&c, admission::SEASON, serde_json::to_vec(&season)?)?;
    assert!(!enqueue_publication(&db, &c, &season).await?);

    let schema::Snapshot::Event(mut event) =
        schema::Snapshot::decode(&wire("advance_schedule")?, false, now)?
    else {
        return Err("missing scheduled event fixture".into());
    };
    event.source_observed_at = now.to_string();
    event.event[0].lock_at = (now + 60).to_string();
    event.event[0].scheduled_start = (now + 61).to_string();
    event.event[0].scheduled_end = (now + 62).to_string();
    let schedule = publication(&c, admission::EVENT, serde_json::to_vec(&event)?)?;
    assert!(!enqueue_publication(&db, &c, &schedule).await?);
    advance_watermarks(&db, &c, "3").await?;
    assert!(enqueue_publication(&db, &c, &season).await?);
    assert!(enqueue_publication(&db, &c, &schedule).await?);

    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
         VALUES('league-route@example.invalid','unused','active',now(),'en') RETURNING id",
    )
    .fetch_one(&db.pool)
    .await?;
    let token = "a".repeat(64);
    let csrf = "b".repeat(64);
    sqlx::query(
        "INSERT INTO web_sessions(id_hash,account_id,csrf_token,user_agent_summary,idle_expires_at,absolute_expires_at,authorization_generation)
         VALUES($1,$2,$3,'league route test',now()+interval '1 hour',now()+interval '1 day',(SELECT native_security_generation FROM accounts WHERE id=$2))",
    )
    .bind(Sha256::digest(token.as_bytes()).to_vec())
    .bind(account)
    .bind(&csrf)
    .execute(&db.pool)
    .await?;
    let cookie = format!("{}={token}", oteryn_web::session::COOKIE_NAME);
    let get = |lang| {
        Request::get(format!("/{lang}/league"))
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
    };
    let post = |lang: &str, token: &str, choice: &str| {
        Request::post(format!("/{lang}/league/prediction"))
            .header(header::COOKIE, &cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "_csrf={token}&world={}&event={}&epoch=3&generation=1&revision=1&choice={choice}",
                event.world_id, event.event_id
            )))
    };
    let app = |flags, sample| {
        web::public_router(
            League::new(
                db.pool.clone(),
                flags,
                runtime::GameAuthority::new(c.clone()),
            ),
            runtime::unix_now,
            sample,
        )
    };
    let live = app(flags(), false);
    let samples = app(flags(), true);
    let disabled = app(Flags::default(), true);
    for lang in ["en", "pl"] {
        for request in [get(lang)?, post(lang, &csrf, "completed")?] {
            let response = disabled.clone().oneshot(request).await?;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }
        for (router, sample) in [(&live, false), (&samples, true)] {
            let response = router.clone().oneshot(get(lang)?).await?;
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "GET {lang}, sample={sample}"
            );
            let body = to_bytes(response.into_body(), 64 * 1024).await?;
            let html = std::str::from_utf8(&body)?;
            assert!(html.contains(&format!("<html lang=\"{lang}\">")));
            assert!(html.contains("Verified Game Guild"));
            assert_eq!(html.contains("Aldric Guild"), sample);
            assert!(html.contains(&format!("action=\"/{lang}/league/prediction\"")));
        }
    }

    for (lang, token, choice, status) in [
        ("en", "invalid", "completed", StatusCode::FORBIDDEN),
        (
            "pl",
            csrf.as_str(),
            "not-an-option",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        ("pl", csrf.as_str(), "completed", StatusCode::SEE_OTHER),
        ("en", csrf.as_str(), "timed-out", StatusCode::CONFLICT),
    ] {
        let router = if lang == "pl" { &live } else { &samples };
        let response = router.clone().oneshot(post(lang, token, choice)?).await?;
        assert_eq!(response.status(), status, "POST {lang}, choice={choice}");
        if status == StatusCode::SEE_OTHER {
            assert_eq!(response.headers()[header::LOCATION], "/pl/league");
        }
    }

    let restarted = app(flags(), false);
    let response = restarted.clone().oneshot(get("en")?).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 64 * 1024).await?;
    let html = std::str::from_utf8(&body)?;
    assert!(html.contains("data-prediction-choice") && html.contains("completed"));
    assert!(!html.contains("action=\"/en/league/prediction\""));

    // A decision lacking audit evidence under the configured authority still fences both routes.
    assert_eq!(
        sqlx::query("DELETE FROM league_audit WHERE authority=$1")
            .bind(&c.authority)
            .execute(&db.pool)
            .await?
            .rows_affected(),
        1
    );
    for request in [get("en")?, post("pl", &csrf, "completed")?] {
        let response = restarted.clone().oneshot(request).await?;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
    let stored: Vec<(Uuid, String, Uuid, Uuid, String)> = sqlx::query_as(
        "SELECT account_id,authority,world_id,event_id,choice FROM league_predictions",
    )
    .fetch_all(&db.pool)
    .await?;
    assert_eq!(
        stored,
        [(
            account,
            c.authority.clone(),
            schema::id(&event.world_id)?,
            schema::id(&event.event_id)?,
            "completed".into()
        )]
    );

    let export = ExportConfig { enabled: true };
    assert_eq!(
        stream_download(&db.pool, &export, &token).await.err(),
        Some(StatusCode::FORBIDDEN)
    );
    sqlx::query("UPDATE web_sessions SET sudo_until=now()+interval '1 minute' WHERE account_id=$1")
        .bind(account)
        .execute(&db.pool)
        .await?;
    let body = stream_download(&db.pool, &export, &token)
        .await
        .map_err(|status| format!("account export returned {status}"))?;
    let body = to_bytes(body, 64 * 1024).await?;
    let document: serde_json::Value = serde_json::from_slice(&body)?;
    let exported = document["league_predictions"]
        .as_array()
        .ok_or("missing prediction export")?;
    assert_eq!(exported.len(), 1);
    assert_eq!(exported[0]["authority"], c.authority);
    assert_eq!(exported[0]["event_id"], event.event_id);
    assert_eq!(exported[0]["choice"], "completed");
    db.close().await
}

#[tokio::test]
async fn postgres_league_watermark_expires_while_waiting_for_projection_lock() -> TestResult {
    use axum::{body::Body, http::Request, http::StatusCode};
    use std::{
        sync::atomic::{AtomicU64, Ordering},
        time::Duration,
    };
    use tower::ServiceExt;

    static CLOCK: AtomicU64 = AtomicU64::new(NOW);
    static SAMPLED_AT: AtomicU64 = AtomicU64::new(0);
    fn read_clock() -> Result<u64> {
        let now = CLOCK.load(Ordering::Relaxed);
        SAMPLED_AT.store(now, Ordering::Relaxed);
        Ok(now)
    }

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let app = web::router_with_clock(
        League::new(
            db.pool.clone(),
            flags(),
            Trusted {
                generation: 1,
                complete: NOW - 29,
            },
        )
        .with_read_clock(read_clock)
        // Allow the observer time to see the waiter and release the lock.
        .with_read_lock_timeout("1500ms"),
        || CLOCK.load(Ordering::Relaxed) as i64,
    );
    let request = || Request::builder().uri("/en/league").body(Body::empty());
    assert_eq!(
        app.clone().oneshot(request()?).await?.status(),
        StatusCode::OK
    );

    let mut writer = db.pool.begin().await?;
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *writer)
        .await?;
    sqlx::query("SELECT pg_advisory_xact_lock('league_subjects'::regclass::oid::int, 94000003)")
        .execute(&mut *writer)
        .await?;
    let expire_and_release = async {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM pg_locks WHERE locktype='advisory'
                     AND mode='ShareLock' AND NOT granted AND $1=ANY(pg_blocking_pids(pid)))",
                )
                .bind(blocker)
                .fetch_one(&mut *writer)
                .await?;
                if waiting {
                    return Ok::<_, sqlx::Error>(());
                }
            }
        })
        .await
        .map_err(|_| "league read did not wait for the projection lock")??;
        CLOCK.store(NOW + 1, Ordering::Relaxed);
        writer.rollback().await?;
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    let (response, released) = tokio::join!(app.oneshot(request()?), expire_and_release);
    released?;
    let status = response?.status();
    db.close().await?;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(SAMPLED_AT.load(Ordering::Relaxed), NOW + 1);
    Ok(())
}

#[tokio::test]
async fn postgres_obsolete_fence_still_refuses_forged_admission_metadata() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let started = std::time::Instant::now();
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let c = real_config(dir.path());
    write_recovery(&c, "1")?;
    let p = publication(&c, admission::EVENT, wire("settlement")?)?;
    enqueue_publication(&db, &c, &p).await?;
    write_recovery(&c, "2")?;
    let meta = admission::prepare(&c, p.path, &p.body, &c.client_spki_sha256)?;
    sqlx::query("UPDATE league_feed_inbox SET meta=$1")
        .bind(serde_json::to_vec(&meta)?)
        .execute(&db.pool)
        .await?;
    write_recovery(&c, "3")?;
    assert!(
        runtime::FeedJob {
            pool: db.pool.clone()
        }
        .run_config(c)
        .await
        .is_err()
    );
    let conflicted: bool = sqlx::query_scalar("SELECT conflicted FROM league_feed_state")
        .fetch_one(&db.pool)
        .await?;
    assert!(conflicted);
    db.close().await?;
    eprintln!(
        "postgres_obsolete_fence_still_refuses_forged_admission_metadata duration={:?}",
        started.elapsed()
    );
    Ok(())
}

#[derive(Debug)]
struct StalledAuthority;
impl Authority for StalledAuthority {
    async fn fence(&self, tx: &mut Transaction<'_, Postgres>, _: u64) -> Result<Fence> {
        sqlx::query("SELECT pg_sleep(10)")
            .execute(&mut **tx)
            .await?;
        Err(Error::Unavailable)
    }
    async fn verify(
        &self,
        _: &mut Transaction<'_, Postgres>,
        _: &Delivery<'_>,
        _: &schema::Snapshot,
    ) -> Result<()> {
        Err(Error::Unavailable)
    }
}
#[tokio::test]
async fn postgres_league_database_execution_has_a_deadline() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let league = League::new(db.pool.clone(), flags(), StalledAuthority);
    let started = std::time::Instant::now();
    assert!(league.read(NOW).await.is_err());
    assert!(started.elapsed() < std::time::Duration::from_secs(4));
    db.close().await
}

#[tokio::test]
async fn postgres_independent_schemas_do_not_share_league_fences() -> TestResult {
    let started = std::time::Instant::now();
    let a = Db::new().await?.ok_or("PostgreSQL required")?;
    let b = Db::new().await?.ok_or("PostgreSQL required")?;
    let mut blocker = a.pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock('league_subjects'::regclass::oid::int, 94000003)")
        .execute(&mut *blocker)
        .await?;
    let league = frozen_league(b.pool.clone(), CountedAuthority(Default::default()));
    assert!(league.read(NOW).await?.is_empty());
    blocker.rollback().await?;
    a.close().await?;
    b.close().await?;
    eprintln!(
        "postgres_independent_schemas_do_not_share_league_fences duration={:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn expired_subject_allows_next_publication() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let c = real_config(dir.path());
    write_recovery(&c, "1")?;
    let job = runtime::FeedJob {
        pool: db.pool.clone(),
    };

    let season = String::from_utf8(wire("tied_guilds_frozen")?)?;
    let first = publication(&c, admission::SEASON, season.clone().into_bytes())?;
    enqueue_publication(&db, &c, &first).await?;
    job.run_config(c.clone()).await?;
    sqlx::query("UPDATE league_subjects SET finalized_at=1")
        .execute(&db.pool)
        .await?;
    let later = season.replace(
        r#""projection_revision":"2""#,
        r#""projection_revision":"3""#,
    );
    for p in [
        publication(&c, admission::SEASON, later.into_bytes())?,
        publication(&c, admission::EVENT, wire("settlement")?)?,
    ] {
        enqueue_publication(&db, &c, &p).await?;
    }
    job.run_config(c).await?;
    let done: i64 =
        sqlx::query_scalar("SELECT count(*) FROM league_feed_requests WHERE state='done'")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(done, 3);
    db.close().await
}

#[tokio::test]
async fn locked_cannot_close_without_settlement() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let c = real_config(dir.path());
    write_recovery(&c, "1")?;
    let job = runtime::FeedJob {
        pool: db.pool.clone(),
    };

    let locked = String::from_utf8(wire("advance_schedule")?)?.replace("SCHEDULED", "LOCKED");
    let closed = String::from_utf8(wire("settlement")?)?
        .replace("SETTLED", "CLOSED")
        .replace("NATIVE_RESULT", "FINAL_FREEZE");
    for raw in [locked, closed] {
        let p = publication(&c, admission::EVENT, raw.into_bytes())?;
        enqueue_publication(&db, &c, &p).await?;
    }
    let _result = job.run_config(c).await;
    let refused: i64 =
        sqlx::query_scalar("SELECT count(*) FROM league_feed_requests WHERE state='refused'")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(refused, 1);
    db.close().await
}

#[tokio::test]
async fn reordered_correction_drains_after_predecessor() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let c = real_config(dir.path());
    write_recovery(&c, "1")?;
    for name in ["correction", "settlement", "final_freeze"] {
        enqueue_publication(&db, &c, &publication(&c, admission::EVENT, wire(name)?)?).await?;
    }
    let job = runtime::FeedJob {
        pool: db.pool.clone(),
    };
    job.run_config(c.clone()).await?;
    job.run_config(c).await?;
    let done: i64 = sqlx::query_scalar("SELECT count(*) FROM league_feed_inbox WHERE state='done'")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(done, 3);
    let conflicted: bool = sqlx::query_scalar("SELECT conflicted FROM league_feed_state")
        .fetch_one(&db.pool)
        .await?;
    assert!(!conflicted);
    db.close().await
}

#[tokio::test]
async fn same_epoch_recovery_drains_a_retained_revision_gap() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Db::new().await?.ok_or("PostgreSQL is required")?;
    let dir = tempfile::tempdir()?;
    let c = real_config(dir.path());
    write_recovery(&c, "1")?;
    for name in ["settlement", "correction", "final_freeze"] {
        enqueue_publication(&db, &c, &publication(&c, admission::EVENT, wire(name)?)?).await?;
    }
    advance_watermarks(&db, &c, "3").await?;
    let league = League::new(
        db.pool.clone(),
        flags(),
        runtime::GameAuthority::new(c.clone()),
    );
    assert_eq!(league.read(runtime::now()?).await?.len(), 1);

    write_recovery(&c, "2")?;
    let recovered = String::from_utf8(wire("final_freeze")?)?.replace(
        "\"projection_revision\":\"4\"",
        "\"projection_revision\":\"7\"",
    );
    enqueue_publication(
        &db,
        &c,
        &publication(&c, admission::EVENT, recovered.into_bytes())?,
    )
    .await?;
    advance_watermarks(&db, &c, "3").await?;
    assert_eq!(
        sqlx::query_as::<_, (bool, bool)>("SELECT ready,conflicted FROM league_feed_state")
            .fetch_one(&db.pool)
            .await?,
        (true, false)
    );
    assert_eq!(
        sqlx::query_as::<_, (String, String)>(
            "SELECT revision::text,recovery_generation::text FROM league_subjects"
        )
        .fetch_one(&db.pool)
        .await?,
        ("7".into(), "2".into())
    );
    assert_eq!(league.read(runtime::now()?).await?.len(), 1);
    db.close().await
}

async fn seed_legacy_nonterminal_cursor(
    db: &Db,
    c: &config::Config,
) -> std::result::Result<String, Box<dyn std::error::Error>> {
    write_recovery(c, "1")?;
    let scheduled = String::from_utf8(wire("advance_schedule")?)?;
    let original = scheduled.replace(
        "\"projection_revision\":\"1\"",
        "\"projection_revision\":\"4\"",
    );
    enqueue_publication(
        db,
        c,
        &publication(c, admission::EVENT, original.into_bytes())?,
    )
    .await?;
    advance_watermarks(db, c, "3").await?;

    // A nonterminal cursor written before the generation column existed.
    sqlx::query("UPDATE league_feed_withdrawals SET recovery_generation=NULL")
        .execute(&db.pool)
        .await?;
    assert_eq!(nonterminal_cursor(db).await?, ("4".into(), None, false));
    Ok(scheduled)
}

async fn nonterminal_cursor(
    db: &Db,
) -> std::result::Result<(String, Option<String>, bool), sqlx::Error> {
    sqlx::query_as(
        "SELECT revision::text, recovery_generation::text,
                EXISTS(SELECT 1 FROM league_subjects)
         FROM league_feed_withdrawals",
    )
    .fetch_one(&db.pool)
    .await
}

#[tokio::test]
async fn unchanged_generation_requires_legacy_nonterminal_cursor_predecessors() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Db::new().await?.ok_or("PostgreSQL is required")?;
    let dir = tempfile::tempdir()?;
    let c = real_config(dir.path());
    let scheduled = seed_legacy_nonterminal_cursor(&db, &c).await?;
    let gap = scheduled
        .replace(
            r#""projection_revision":"1""#,
            r#""projection_revision":"7""#,
        )
        .replace(r#""state":"SCHEDULED""#, r#""state":"LOCKED""#);
    let gap = publication(&c, admission::EVENT, gap.into_bytes())?;
    let job = runtime::FeedJob {
        pool: db.pool.clone(),
    };
    assert!(!enqueue_publication(&db, &c, &gap).await?);
    job.run_config(c.clone()).await?;
    assert_eq!(nonterminal_cursor(&db).await?, ("4".into(), None, false));
    assert!(!enqueue_publication(&db, &c, &gap).await?);

    for revision in ["5", "6"] {
        let next = scheduled.replace(
            r#""projection_revision":"1""#,
            &format!(r#""projection_revision":"{revision}""#),
        );
        enqueue_publication(
            &db,
            &c,
            &publication(&c, admission::EVENT, next.into_bytes())?,
        )
        .await?;
    }
    job.run_config(c.clone()).await?;
    job.run_config(c.clone()).await?;
    assert_eq!(
        nonterminal_cursor(&db).await?,
        ("7".into(), Some("1".into()), false)
    );
    assert!(enqueue_publication(&db, &c, &gap).await?);
    db.close().await
}

#[tokio::test]
async fn same_epoch_recovery_binds_a_legacy_nonterminal_cursor() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let db = Db::new().await?.ok_or("PostgreSQL is required")?;
    let dir = tempfile::tempdir()?;
    let c = real_config(dir.path());
    let scheduled = seed_legacy_nonterminal_cursor(&db, &c).await?;

    write_recovery(&c, "2")?;
    let recovered = scheduled
        .replace(
            "\"projection_revision\":\"1\"",
            "\"projection_revision\":\"7\"",
        )
        .replace("\"state\":\"SCHEDULED\"", "\"state\":\"LOCKED\"");
    enqueue_publication(
        &db,
        &c,
        &publication(&c, admission::EVENT, recovered.clone().into_bytes())?,
    )
    .await?;
    advance_watermarks(&db, &c, "3").await?;
    assert_eq!(
        nonterminal_cursor(&db).await?,
        ("7".into(), Some("2".into()), false)
    );
    assert_eq!(
        sqlx::query_as::<_, (bool, bool)>("SELECT ready,conflicted FROM league_feed_state")
            .fetch_one(&db.pool)
            .await?,
        (true, false)
    );
    // Once bound, a later gap in that same generation still waits.
    let gap = recovered.replace(
        "\"projection_revision\":\"7\"",
        "\"projection_revision\":\"9\"",
    );
    enqueue_publication(
        &db,
        &c,
        &publication(&c, admission::EVENT, gap.into_bytes())?,
    )
    .await?;
    runtime::FeedJob {
        pool: db.pool.clone(),
    }
    .run_config(c.clone())
    .await?;
    assert_eq!(
        nonterminal_cursor(&db).await?,
        ("7".into(), Some("2".into()), false)
    );
    let pending: i64 =
        sqlx::query_scalar("SELECT count(*) FROM league_feed_inbox WHERE state='pending'")
            .fetch_one(&db.pool)
            .await?;
    assert_eq!(pending, 1);
    db.close().await
}

#[test]
fn prediction_deadline_and_final_score() -> TestResult {
    let schema::Snapshot::Event(open) =
        schema::Snapshot::decode(&wire("advance_schedule")?, false, NOW)?
    else {
        return Err("missing scheduled event".into());
    };
    let event = &open.event[0];
    let deadline = schema::number(&event.lock_at, false)?;
    assert!(predictions::open(event, deadline - 2));
    assert!(!predictions::open(event, deadline - 1));
    assert!(!predictions::open(event, deadline));
    assert_eq!(predictions::final_score(event, "completed"), None);

    let schema::Snapshot::Event(closed) =
        schema::Snapshot::decode(&wire("final_freeze")?, false, NOW)?
    else {
        return Err("missing closed event".into());
    };
    let mut invalid = closed.clone();
    invalid.event[0].outcome = vec!["unlisted".into()];
    assert!(matches!(
        schema::Snapshot::decode(&serde_json::to_vec(&invalid)?, false, NOW),
        Err(Error::Invalid)
    ));
    let mut event = closed.event[0].clone();
    assert_eq!(predictions::final_score(&event, "timed-out"), Some(1));
    assert_eq!(predictions::final_score(&event, "completed"), Some(0));
    event.state = "SETTLED".into();
    assert_eq!(predictions::final_score(&event, "timed-out"), None);
    event.state = "CLOSED".into();
    event.outcome.clear();
    assert_eq!(predictions::final_score(&event, "completed"), None);
    Ok(())
}

#[tokio::test]
async fn verified_prediction_and_standings_lifecycle() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let c = real_config(dir.path());
    write_recovery(&c, "1")?;
    let league = League::new(
        db.pool.clone(),
        flags(),
        runtime::GameAuthority::new(c.clone()),
    );
    let player: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
         VALUES('predictor@example.invalid','unused','active',now(),'en') RETURNING id",
    )
    .fetch_one(&db.pool)
    .await?;
    let other: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
         VALUES('other-predictor@example.invalid','unused','active',now(),'en') RETURNING id",
    )
    .fetch_one(&db.pool)
    .await?;
    let now = runtime::now()?;
    let closing_time = now + 12;
    let schema::Snapshot::Event(mut snapshot) =
        schema::Snapshot::decode(&wire("advance_schedule")?, false, now)?
    else {
        return Err("missing event fixture".into());
    };
    snapshot.source_observed_at = now.to_string();
    snapshot.event[0].lock_at = (closing_time - 2).to_string();
    snapshot.event[0].scheduled_start = (closing_time - 1).to_string();
    snapshot.event[0].scheduled_end = closing_time.to_string();
    enqueue_publication(
        &db,
        &c,
        &publication(&c, admission::EVENT, serde_json::to_vec(&snapshot)?)?,
    )
    .await?;
    advance_watermarks(&db, &c, "3").await?;
    assert_eq!(league.overview(Some(player)).await?.active.len(), 1);
    let form = |revision: &str, choice: &str| {
        serde_json::from_value::<predictions::Form>(serde_json::json!({
            "_csrf": "",
            "world": snapshot.world_id,
            "event": snapshot.event_id,
            "epoch": "3",
            "generation": "1",
            "revision": revision,
            "choice": choice,
        }))
    };
    assert!(matches!(
        league
            .predict(Uuid::now_v7(), form("1", "completed")?)
            .await,
        Err(Error::Denied)
    ));
    assert!(matches!(
        league.predict(player, form("2", "completed")?).await,
        Err(Error::Conflict)
    ));
    assert!(matches!(
        league.predict(player, form("01", "completed")?).await,
        Err(Error::Invalid)
    ));
    assert!(matches!(
        league.predict(player, form("1", "not-an-option")?).await,
        Err(Error::Invalid)
    ));
    let (a, b) = tokio::join!(
        league.predict(player, form("1", "completed")?),
        league.predict(player, form("1", "completed")?),
    );
    assert!(matches!(
        (a, b),
        (Ok(()), Err(Error::Conflict)) | (Err(Error::Conflict), Ok(()))
    ));
    assert!(league.overview(Some(other)).await?.choices.is_empty());
    let first = league.overview(Some(player)).await?;
    assert_eq!(first.choices.values().collect::<Vec<_>>(), ["completed"]);

    while runtime::now()? < closing_time {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    advance_watermarks(&db, &c, "3").await?;
    assert!(matches!(
        league.predict(other, form("1", "completed")?).await,
        Err(Error::Conflict)
    ));

    for state in ["LOCKED", "SETTLED", "CLOSED"] {
        snapshot.projection_revision =
            (schema::number(&snapshot.projection_revision, false)? + 1).to_string();
        snapshot.source_observed_at = runtime::now()?.to_string();
        let record = &mut snapshot.event[0];
        record.state = state.into();
        if state == "SETTLED" {
            record.decided_at = vec![snapshot.source_observed_at.clone()];
            record.evidence_sha256 = vec!["ab".repeat(32)];
            record.outcome = vec!["completed".into()];
            record.reason_code = "NATIVE_RESULT".into();
        }
        if state == "CLOSED" {
            record.reason_code = "FINAL_FREEZE".into();
        }
        enqueue_publication(
            &db,
            &c,
            &publication(&c, admission::EVENT, serde_json::to_vec(&snapshot)?)?,
        )
        .await?;
        advance_watermarks(&db, &c, "3").await?;
    }
    let schema::Snapshot::Season(mut standings) =
        schema::Snapshot::decode(&wire("tied_guilds_frozen")?, true, runtime::now()?)?
    else {
        return Err("missing standings fixture".into());
    };
    standings.source_observed_at = runtime::now()?.to_string();
    let standings = publication(&c, admission::SEASON, serde_json::to_vec(&standings)?)?;
    enqueue_publication(&db, &c, &standings).await?;
    advance_watermarks(&db, &c, "3").await?;
    for _ in 0..2 {
        let overview = league.overview(Some(player)).await?;
        assert!(overview.active.is_empty());
        let mut decisions = overview.decisions.into_iter();
        let Some(schema::Snapshot::Season(season)) = decisions.next() else {
            return Err("expected verified standings".into());
        };
        assert_eq!(season.season[0].standings.len(), 2);
        let Some(schema::Snapshot::Event(event)) = decisions.next() else {
            return Err("expected final verified event".into());
        };
        let choice = overview
            .choices
            .values()
            .next()
            .ok_or("missing saved choice")?;
        assert_eq!(predictions::final_score(&event.event[0], choice), Some(1));
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM league_predictions")
        .fetch_one(&db.pool)
        .await?;
    assert_eq!(count, 1);
    // A conflicting rewrite at the installed revision still closes serving.
    snapshot.source_observed_at = runtime::now()?.to_string();
    snapshot.event[0].outcome = vec!["timed-out".into()];
    let rewrite = publication(&c, admission::EVENT, serde_json::to_vec(&snapshot)?)?;
    enqueue_publication(&db, &c, &rewrite).await?;
    let worker = runtime::FeedJob {
        pool: db.pool.clone(),
    };
    assert!(matches!(
        worker.run_config(c).await,
        Err(Error::Unavailable)
    ));
    assert!(matches!(
        league.overview(Some(player)).await,
        Err(Error::Unavailable)
    ));
    db.close().await
}

#[tokio::test]
async fn postgres_feed_worker_sheds_held_inbox_table_lock() -> TestResult {
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let c = real_config(dir.path());
    write_recovery(&c, "1")?;
    runtime::initialize(&db.pool, &c).await?;
    let job = runtime::FeedJob {
        pool: db.pool.clone(),
    };

    let mut blocker = db.pool.begin().await?;
    sqlx::query("LOCK TABLE league_feed_inbox IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *blocker)
        .await?;
    let result =
        tokio::time::timeout(std::time::Duration::from_secs(2), job.run_config(c.clone())).await?;
    assert!(
        matches!(result, Err(Error::Database(ref error))
            if error.as_database_error().and_then(|error| error.code()).as_deref() == Some("55P03")),
        "{result:?}"
    );
    blocker.rollback().await?;
    job.run_config(c).await?;
    db.close().await
}

#[tokio::test]
async fn postgres_each_snapshot_uses_its_own_family_watermark() -> TestResult {
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let c = real_config(dir.path());
    write_recovery(&c, "1")?;
    let clock = runtime::now()?;
    let raw = String::from_utf8(wire("settlement")?)?.replace(
        "\"source_observed_at\":\"1790000200\"",
        &format!("\"source_observed_at\":\"{clock}\""),
    );
    let event = publication(&c, admission::EVENT, raw.into_bytes())?;
    enqueue_publication(&db, &c, &event).await?;
    let job = runtime::FeedJob {
        pool: db.pool.clone(),
    };
    let watermark = |family: &str,
                     complete: u64|
     -> std::result::Result<Publication, Box<dyn std::error::Error>> {
        publication(
            &c,
            admission::WATERMARK,
            serde_json::to_vec(&admission::Watermark {
                contract_version: 1,
                operation: "PublishLeagueWatermarkV1".into(),
                source_authority: c.authority.clone(),
                family: family.into(),
                projection_epoch: "3".into(),
                complete_through: complete.to_string(),
                observed_at: clock.to_string(),
            })?,
        )
    };
    for family in ["world_event_outcome", "guild_season"] {
        enqueue_publication(&db, &c, &watermark(family, clock - 5)?).await?;
    }
    job.run_config(c.clone()).await?;
    let league = League::new(
        db.pool.clone(),
        flags(),
        runtime::GameAuthority::new(c.clone()),
    );
    assert!(matches!(league.read(clock).await, Err(Error::Unavailable)));
    enqueue_publication(&db, &c, &watermark("world_event_outcome", clock)?).await?;
    job.run_config(c.clone()).await?;
    assert_eq!(league.read(clock).await?.len(), 1);
    sqlx::query("UPDATE league_feed_state SET season_complete=$1")
        .bind(clock as i64 - 31)
        .execute(&db.pool)
        .await?;
    assert!(matches!(league.read(clock).await, Err(Error::Unavailable)));
    db.close().await
}

#[tokio::test]
async fn postgres_equal_content_retains_the_first_observation_and_audit() -> TestResult {
    let Some(db) = Db::new().await? else {
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let c = real_config(dir.path());
    write_recovery(&c, "1")?;
    let first = wire("settlement")?;
    let refresh = String::from_utf8(first.clone())?
        .replace(
            "\"source_observed_at\":\"1790000200\"",
            "\"source_observed_at\":\"1790000201\"",
        )
        .into_bytes();
    let original = publication(&c, admission::EVENT, first.clone())?;
    let retry = publication(&c, admission::EVENT, refresh)?;
    enqueue_publication(&db, &c, &original).await?;
    advance_watermarks(&db, &c, "3").await?;
    assert!(!enqueue_publication(&db, &c, &retry).await?);
    let job = runtime::FeedJob {
        pool: db.pool.clone(),
    };
    job.run_config(c.clone()).await?;
    assert!(enqueue_publication(&db, &c, &retry).await?);
    for table_query in [
        "SELECT wire FROM league_subjects",
        "SELECT wire FROM league_audit",
    ] {
        let wires: Vec<Vec<u8>> = sqlx::query_scalar(table_query).fetch_all(&db.pool).await?;
        assert!(
            wires == [first.clone()],
            "{table_query} must retain the first observation"
        );
    }
    let league = League::new(db.pool.clone(), flags(), runtime::GameAuthority::new(c));
    assert_eq!(league.read(runtime::now()?).await?[0].observed()?, NOW);
    db.close().await
}

#[tokio::test]
async fn database_league_worker_marks_unpublished_family_watermarks() -> TestResult {
    use axum::{
        Router,
        body::{Body, to_bytes},
        http::{Request, StatusCode, header},
        middleware::from_fn_with_state,
    };
    use oteryn_web::{chrome, session};
    use tower::ServiceExt;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    for families in [
        ["world_event_outcome", "guild_season"],
        ["guild_season", "world_event_outcome"],
    ] {
        let db = Db::new()
            .await?
            .ok_or("PORTAL_TEST_DATABASE_URL is required")?;
        let dir = tempfile::tempdir()?;
        let c = real_config(dir.path());
        write_recovery(&c, "1")?;
        let token = "a".repeat(64);
        sqlx::query(
            "WITH player AS (
                INSERT INTO accounts(email,password_hash,status,email_verified_at,locale)
                VALUES('reader@example.invalid','unused','active',now(),'en') RETURNING id
            ) INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,
                                       user_agent_summary,csrf_token)
              SELECT $1,id,now()+interval '1 hour',now()+interval '1 hour','test',repeat('b',64)
              FROM player",
        )
        .bind(Sha256::digest(token.as_bytes()).to_vec())
        .execute(&db.pool)
        .await?;
        let cookie = format!("{}={token}", session::COOKIE_NAME);
        let app = |flags| {
            web::router(League::new(
                db.pool.clone(),
                flags,
                runtime::GameAuthority::new(c.clone()),
            ))
            .layer(from_fn_with_state(
                chrome::Shell {
                    registry: oteryn_ui::Registry::default(),
                    sessions: session::SessionLayer::new(db.pool.clone()),
                },
                chrome::middleware,
            ))
        };
        let assert_page = async |app: &Router, status: StatusCode, marked: bool| -> TestResult {
            for (lang, heading, message) in [
                (
                    "pl",
                    "Wydarzenia świata i sezony gildii",
                    "Autorytatywne wyniki są obecnie niedostępne.",
                ),
                (
                    "en",
                    "World events and guild seasons",
                    "Authoritative results are currently unavailable.",
                ),
            ] {
                for cookie in [None, Some(&cookie)] {
                    let mut request =
                        Request::get(format!("/{lang}/league")).header(header::ACCEPT, "text/html");
                    if let Some(cookie) = cookie {
                        request = request.header(header::COOKIE, cookie);
                    }
                    let response = app.clone().oneshot(request.body(Body::empty())?).await?;
                    assert_eq!(response.status(), status, "{lang}, {families:?}");
                    assert_eq!(
                        response.headers().get("x-oteryn-game-data"),
                        marked
                            .then_some(axum::http::HeaderValue::from_static("unavailable"))
                            .as_ref(),
                        "{lang}, {families:?}"
                    );
                    if status != StatusCode::NOT_FOUND {
                        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
                    }
                    if status == StatusCode::OK {
                        let body = to_bytes(response.into_body(), 100_000).await?;
                        assert!(std::str::from_utf8(&body)?.contains("data-event="));
                    } else if marked {
                        assert_eq!(response.headers()[header::CONTENT_LANGUAGE], lang);
                        assert!(
                            response.headers()[header::CONTENT_TYPE]
                                .to_str()?
                                .starts_with("text/html")
                        );
                        let body = to_bytes(response.into_body(), 100_000).await?;
                        let html = std::str::from_utf8(&body)?;
                        assert!(html.contains(&format!("<html lang=\"{lang}\"")));
                        let (_, main) = html
                            .split_once("<main id=\"main\"")
                            .ok_or("missing main landmark")?;
                        let (main, _) =
                            main.split_once("</main>").ok_or("unclosed main landmark")?;
                        assert!(main.contains(&format!("<h1>{heading}</h1>")));
                        assert!(main.contains(&format!("<p role=\"status\">{message}</p>")));
                        assert!(!main.contains("<form"));
                    }
                }
            }
            Ok(())
        };
        let enabled = app(flags());
        let unavailable = StatusCode::SERVICE_UNAVAILABLE;
        assert_page(&enabled, unavailable, true).await?;

        let worker_pool = PgPoolOptions::new()
            .max_connections(4)
            .connect_with(
                db.pool
                    .connect_options()
                    .as_ref()
                    .clone()
                    .options([("search_path", format!("{},pg_catalog", db.schema))]),
            )
            .await?;
        let worker = runtime::FeedJob {
            pool: worker_pool.clone(),
        };
        worker.run_config(c.clone()).await?;
        let state: (bool, i64, i64) = sqlx::query_as(
            "SELECT ready,event_complete,season_complete FROM league_feed_state WHERE authority=$1",
        )
        .bind(&c.authority)
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(state, (false, 0, 0));
        assert_page(&enabled, unavailable, true).await?;
        assert_page(&app(Flags::default()), StatusCode::NOT_FOUND, false).await?;

        let mut writer = db.pool.begin().await?;
        sqlx::query(
            "SELECT pg_advisory_xact_lock('league_subjects'::regclass::oid::int, 94000003)",
        )
        .execute(&mut *writer)
        .await?;
        assert_page(&enabled, unavailable, false).await?;
        writer.rollback().await?;
        let snapshot = publication(&c, admission::EVENT, current_settlement()?)?;
        assert!(!enqueue_publication(&db, &c, &snapshot).await?);
        assert_page(&enabled, unavailable, true).await?;

        for (i, family) in families.into_iter().enumerate() {
            let clock = runtime::now()?.to_string();
            let watermark = admission::Watermark {
                contract_version: 1,
                operation: "PublishLeagueWatermarkV1".into(),
                source_authority: c.authority.clone(),
                family: family.into(),
                projection_epoch: "3".into(),
                complete_through: clock.clone(),
                observed_at: clock,
            };
            let p = publication(&c, admission::WATERMARK, serde_json::to_vec(&watermark)?)?;
            assert!(!enqueue_publication(&db, &c, &p).await?);
            assert!(!enqueue_publication(&db, &c, &p).await?);
            runtime::FeedJob {
                pool: worker_pool.clone(),
            }
            .run_config(c.clone())
            .await?;
            assert!(enqueue_publication(&db, &c, &p).await?);
            let restarted = app(flags());
            if i == 0 {
                assert_page(&restarted, unavailable, true).await?;
                write_recovery(&c, "2")?;
                assert_page(&restarted, unavailable, false).await?;
                write_recovery(&c, "1")?;
            } else {
                assert!(enqueue_publication(&db, &c, &snapshot).await?);
                assert_page(&restarted, StatusCode::OK, false).await?;
            }
        }
        // A restored partial row with an expired watermark is an operational refusal.
        sqlx::query("UPDATE league_feed_state SET ready=false,event_complete=$1,season_complete=0")
            .bind(i64::try_from(runtime::now()?.saturating_sub(30))?)
            .execute(&db.pool)
            .await?;
        assert_page(&enabled, unavailable, false).await?;
        sqlx::query("UPDATE league_feed_state SET conflicted=true,event_complete=0")
            .execute(&db.pool)
            .await?;
        assert_page(&enabled, unavailable, false).await?;
        worker_pool.close().await;
        db.close().await?;
    }
    Ok(())
}
