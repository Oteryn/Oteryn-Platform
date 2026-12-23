use super::*;
use crate::{keys, runtime};
use sqlx::{PgConnection, postgres::PgPoolOptions};
use std::{cell::RefCell, sync::Arc, time::Duration};
use uuid::Uuid;
use zeroize::Zeroizing;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Default)]
struct Memory(RefCell<Option<Zeroizing<Vec<u8>>>>);
impl std::fmt::Debug for Memory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Memory([redacted])")
    }
}
impl keys::KeyStorage for Memory {
    fn load(&self) -> Result<Option<Zeroizing<Vec<u8>>>, keys::KeyError> {
        Ok(self.0.borrow().clone())
    }
    fn save(&self, bytes: &[u8]) -> Result<(), keys::KeyError> {
        *self.0.borrow_mut() = Some(Zeroizing::new(bytes.to_vec()));
        Ok(())
    }
}
#[derive(Debug)]
struct Accounts;
impl AccountStateLookup for Accounts {
    fn state<'a>(&'a self, db: &'a mut PgConnection, account: Uuid) -> Future<'a, AccountState> {
        Box::pin(async move {
            let status: Option<String> =
                sqlx::query_scalar("SELECT status FROM accounts WHERE id=$1 FOR UPDATE")
                    .bind(account)
                    .fetch_optional(db)
                    .await
                    .map_err(|_| Error::Unavailable)?;
            Ok(if status.as_deref() == Some("active") {
                AccountState::Active
            } else {
                AccountState::Unknown
            })
        })
    }
}
struct Fixture {
    db: runtime::tests::Database,
    request: AdmissionRequest,
    authority: NativeTickets,
    signer: Arc<dyn GrantSigner>,
    directory: std::path::PathBuf,
    account: Uuid,
}
impl Fixture {
    async fn new() -> Result<Self, Box<dyn std::error::Error>> {
        Self::with_host("node.example.test").await
    }
    async fn with_host(host: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let db = runtime::tests::Database::new()
            .await?
            .ok_or("PORTAL_TEST_DATABASE_URL required")?;
        db.assignments().await?;
        let world: Uuid = runtime::tests::WORLD.parse()?;
        let channel: Uuid = runtime::tests::CHANNEL.parse()?;
        let account = Uuid::now_v7();
        let character = Uuid::now_v7();
        sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at) VALUES($1,$2,'test-only','active','en',now())")
            .bind(account).bind(format!("{account}@example.test")).execute(&db.pool).await?;
        sqlx::query("UPDATE account_character_feed SET highest_epoch='1',watermark_epoch='1',source_authority='game',complete_through=floor(extract(epoch FROM statement_timestamp())),observed_at=ceil(extract(epoch FROM statement_timestamp()))")
            .execute(&db.pool).await?;
        sqlx::query("INSERT INTO account_character_snapshots(account_id,source_authority,projection_epoch,projection_revision,source_observed_at,content_digest) VALUES($1,'game','1','1',0,decode(repeat('ab',32),'hex'))")
            .bind(account).execute(&db.pool).await?;
        sqlx::query("INSERT INTO account_characters(account_id,character_id,world_id,name,availability) VALUES($1,$2,$3,'Player','AVAILABLE')")
            .bind(account).bind(character).bind(world).execute(&db.pool).await?;
        let revision = grant::route_revision(1, world, channel, host, 7172, "node.example.test")?;
        sqlx::query("INSERT INTO game_channels(world_id,channel_id,channel_key,native_login_enabled,native_route_host,native_route_port,native_route_tls_server_name,native_route_version,native_route_revision) VALUES($1,$2,'alpha',true,$4,7172,'node.example.test',1,$3)")
            .bind(world).bind(channel).bind(&revision).bind(host).execute(&db.pool).await?;
        let at: i64 =
            sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
                .fetch_one(&db.pool)
                .await?;
        let mut report = runtime::tests::value("1", at).map_err(runtime::tests::TestError::from)?;
        if let oteryn_internal_api::canonical::Value::Object(fields) = &mut report {
            for (name, value) in fields {
                if name == "route_revision" {
                    *value = oteryn_internal_api::canonical::Value::String(revision.clone());
                }
            }
        }
        let report = oteryn_internal_api::canonical::encode(&report)?;
        // Ingestion owns the assignment lock and validates the report, just as production.
        let response = runtime::router(
            db.pool.clone(),
            runtime::tests::settings()?,
            runtime::tests::identities()?,
        )
        .oneshot(runtime::tests::request(
            "/internal/v1/game-auth/native-runtime-status",
            Some("node"),
            report,
        )?)
        .await?;
        assert!(response.status().is_success());
        let ticket = format!("audit05-ticket-{}", Uuid::now_v7());
        let request = AdmissionRequest::decode(format!(r#"{{"protocol_version":2,"game_login_ticket":"{ticket}","attempt_ref":"{}","character_id":"{character}","channel_id":null,"offer":{{"client_build":"0.1.0+test","client_platform":"windows","transports":[{{"protocol_major":1,"transport_profile":1,"alpn":"oteryn-game/1"}}]}}}}"#,Uuid::now_v7()).as_bytes())?;
        sqlx::query("INSERT INTO game_login_tickets(ticket_hash,account_id,game_generation,native_generation,audience,expires_at) VALUES($1,$2,'1','1','oteryn-native-game-gateway',clock_timestamp()+interval '60 seconds')")
            .bind(request.ticket_hash()).bind(account).execute(&db.pool).await?;
        let directory = std::env::temp_dir().join(format!("audit05-{}", Uuid::now_v7()));
        std::fs::create_dir(&directory)?;
        let settings = keys::Settings {
            enabled: true,
            key_purpose: "fresh_entry".into(),
            clock_uncertainty_seconds: 0,
        };
        let registry =
            keys::PublicTrustRegistry::new(db.pool.clone(), settings.clone(), directory.clone())?;
        let mut ring = keys::Keyring::create(settings, Memory::default())?;
        let key = ring.generate_next("audit05")?;
        registry.publish(&key).await?;
        sqlx::query("UPDATE native_game_signing_trust_key_versions SET trusted_at=trusted_at-interval '60 seconds'").execute(&db.pool).await?;
        // Read the trust snapshot before the clock: trusted_key refuses now < observed_at.
        let trust = registry.snapshot().await?;
        let now: i64 =
            sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
                .fetch_one(&db.pool)
                .await?;
        ring.activate("audit05", now as u64, &trust)?;
        let signer: Arc<dyn GrantSigner> = Arc::new(KeyringSigner::new(ring, registry));
        let authority = NativeTickets {
            projection_authority: "game".into(),
            issuance: Issuance {
                enabled: true,
                environment: "testing".into(),
                runtime: runtime::tests::settings()?,
                signer: Some(signer.clone()),
                ..Issuance::default()
            },
        };
        Ok(Self {
            db,
            request,
            authority,
            signer,
            directory,
            account,
        })
    }
    async fn close(self) -> TestResult {
        self.db.close().await?;
        std::fs::remove_dir_all(self.directory)?;
        Ok(())
    }
}
use tower::ServiceExt;

#[tokio::test]
async fn audit05_01_real_admission_empty_cache_one_connection() -> TestResult {
    let mut f = Fixture::new().await?;
    let schema: String = sqlx::query_scalar("SELECT current_schema()")
        .fetch_one(&f.db.pool)
        .await?;
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .after_connect(move |db, _| {
            let schema = schema.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(schema)
                    .execute(db)
                    .await?;
                Ok(())
            })
        })
        .connect(&std::env::var("PORTAL_TEST_DATABASE_URL")?)
        .await?;
    // The signer registry deliberately retains the same single-slot pool.
    let settings = keys::Settings {
        enabled: true,
        key_purpose: "fresh_entry".into(),
        clock_uncertainty_seconds: 0,
    };
    let registry =
        keys::PublicTrustRegistry::new(pool.clone(), settings.clone(), f.directory.clone())?;
    let mut ring = keys::Keyring::create(settings, Memory::default())?;
    let key = ring.generate_next("single-slot")?;
    registry.publish(&key).await?;
    sqlx::query("UPDATE native_game_signing_trust_key_versions SET trusted_at=trusted_at-interval '60 seconds'").execute(&pool).await?;
    let trust = registry.snapshot().await?;
    let at: i64 = sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
        .fetch_one(&pool)
        .await?;
    ring.activate("single-slot", at as u64, &trust)?;
    f.signer = Arc::new(KeyringSigner::new(ring, registry));
    f.authority.issuance.signer = Some(f.signer.clone());
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        store::admit(
            &pool,
            &f.request,
            &Accounts,
            &f.authority,
            Some(f.signer.as_ref()),
            None,
        ),
    )
    .await?;
    assert!(result.is_ok(), "{result:?}");
    pool.close().await;
    f.close().await
}

#[derive(Debug)]
struct DelayedSigner(Arc<dyn GrantSigner>);
impl GrantSigner for DelayedSigner {
    fn prepare(&self) -> Future<'_, ()> {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(1200)).await;
            self.0.prepare().await
        })
    }
    fn sign(&self, payload: &[u8], expires: u64, now: u64) -> Result<String, Error> {
        self.0.sign(payload, expires, now)
    }
    fn resign(&self, input: &str, expires: u64, now: u64) -> Result<String, Error> {
        self.0.resign(input, expires, now)
    }
}
#[tokio::test]
async fn audit05_05_replay_expiry_after_preparation() -> TestResult {
    let f = Fixture::new().await?;
    let first = store::admit(
        &f.db.pool,
        &f.request,
        &Accounts,
        &f.authority,
        Some(f.signer.as_ref()),
        None,
    )
    .await;
    assert!(first.is_ok(), "{first:?}");
    sqlx::query("UPDATE native_admissions SET expires_at_ms=floor(extract(epoch FROM clock_timestamp())*1000)::bigint+1800")
        .execute(&f.db.pool).await?;
    let signer = DelayedSigner(f.signer.clone());
    let result = store::admit(
        &f.db.pool,
        &f.request,
        &Accounts,
        &f.authority,
        Some(&signer),
        None,
    )
    .await;
    assert_eq!(result.err().map(|r| r.error), Some(Error::GrantExpired));
    f.close().await
}

#[tokio::test]
async fn audit05_09_overflow_refuses_entire_world() -> TestResult {
    let f = Fixture::new().await?;
    let world: Uuid = runtime::tests::WORLD.parse()?;
    for index in 0..64 {
        let channel = Uuid::now_v7();
        let host = format!("node-{index}.example.test");
        let revision = grant::route_revision(1, world, channel, &host, 7172, &host)?;
        sqlx::query("INSERT INTO game_channels(world_id,channel_id,channel_key,native_login_enabled,native_route_host,native_route_port,native_route_tls_server_name,native_route_version,native_route_revision) VALUES($1,$2,$3,true,$4,7172,$4,1,$5)")
            .bind(world).bind(channel).bind(format!("channel-{index}")).bind(host).bind(revision).execute(&f.db.pool).await?;
    }
    let mut tx = f.db.pool.begin().await?;
    // Every route lacks fresh evidence at this time; preserve the fail-closed
    // selection assertion without imposing an undocumented World capacity.
    let result = grant::select3(
        &mut tx,
        &f.authority.issuance.runtime,
        world,
        None,
        2000000000,
    )
    .await;
    assert_eq!(result.err(), Some(Error::RouteUnavailable));
    tx.rollback().await?;
    f.close().await
}

#[tokio::test]
async fn audit05_04_replay_waits_for_account_before_attempt() -> TestResult {
    let f = Fixture::new().await?;
    let first = store::admit(
        &f.db.pool,
        &f.request,
        &Accounts,
        &f.authority,
        Some(f.signer.as_ref()),
        None,
    )
    .await;
    assert!(first.is_ok(), "{first:?}");
    let mut writer = f.db.pool.begin().await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(f.account)
        .execute(&mut *writer)
        .await?;
    let pool = f.db.pool.clone();
    let authority = f.authority.clone();
    let signer = f.signer.clone();
    let ticket = f.request.ticket();
    let request = AdmissionRequest::decode(format!(r#"{{"protocol_version":2,"game_login_ticket":"{ticket}","attempt_ref":"{}","character_id":"{}","channel_id":null,"offer":{{"client_build":"0.1.0+test","client_platform":"windows","transports":[{{"protocol_major":1,"transport_profile":1,"alpn":"oteryn-game/1"}}]}}}}"#,f.request.attempt_ref,f.request.character_id).as_bytes())?;
    let task = tokio::spawn(async move {
        store::admit(
            &pool,
            &request,
            &Accounts,
            &authority,
            Some(signer.as_ref()),
            None,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(2),async {
        loop {
            // PostgreSQL caches activity observations for this transaction.
            // Refresh them so the barrier can observe a waiter arriving later.
            sqlx::query("SELECT pg_stat_clear_snapshot()")
                .execute(&mut *writer).await?;
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datid=(SELECT oid FROM pg_database WHERE datname=current_database()) AND pg_backend_pid()=ANY(pg_blocking_pids(pid)) AND wait_event_type='Lock' AND query LIKE '%accounts WHERE id=%')").fetch_one(&mut *writer).await?;
            if waiting { break; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok::<_,sqlx::Error>(())
    }).await??;
    sqlx::query("SET LOCAL lock_timeout='300ms'")
        .execute(&mut *writer)
        .await?;
    sqlx::query("UPDATE accounts SET password_hash='changed-test-password' WHERE id=$1")
        .bind(f.account)
        .execute(&mut *writer)
        .await?;
    writer.commit().await?;
    assert_eq!(
        task.await?.err().map(|r| r.error),
        Some(Error::GrantExpired)
    );
    let expires_at_ms: i64 =
        sqlx::query_scalar("SELECT expires_at_ms FROM native_admissions WHERE attempt_ref=$1")
            .bind(f.request.attempt_ref)
            .fetch_one(&f.db.pool)
            .await?;
    assert_eq!(
        expires_at_ms, 0,
        "credential rotation must expire the retained attempt"
    );
    f.close().await
}

#[tokio::test]
async fn audit05_05_fresh_expiry_after_database_work() -> TestResult {
    let mut f = Fixture::new().await?;
    f.authority.issuance.ttl_seconds = 5;
    // Delay the actual final insert until only half a second remains.
    sqlx::raw_sql("CREATE FUNCTION delay_admission_insert() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_sleep(greatest(0,(NEW.expires_at_ms-extract(epoch FROM clock_timestamp())*1000-500)/1000)); RETURN NEW; END; $$; CREATE TRIGGER delay_admission BEFORE INSERT ON native_admissions FOR EACH ROW EXECUTE FUNCTION delay_admission_insert()")
        .execute(&f.db.pool).await?;
    let result = store::admit(
        &f.db.pool,
        &f.request,
        &Accounts,
        &f.authority,
        Some(f.signer.as_ref()),
        None,
    )
    .await;
    assert_eq!(result.err().map(|r| r.error), Some(Error::GrantExpired));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM native_admissions")
        .fetch_one(&f.db.pool)
        .await?;
    assert_eq!(count, 0);
    f.close().await
}

#[tokio::test]
async fn audit05_05_handle_replacement_rechecks_expiry_after_lock_wait() -> TestResult {
    let f = Fixture::new().await?;
    let first = store::admit(
        &f.db.pool,
        &f.request,
        &Accounts,
        &f.authority,
        Some(f.signer.as_ref()),
        None,
    )
    .await;
    assert!(first.is_ok(), "{first:?}");
    sqlx::query("INSERT INTO native_recovery_handles(handle_hash,account_id,character_id,world_id,channel_id,security_generation,play_generation,attempt_ref,issued_at,expires_at) VALUES(decode(repeat('ab',32),'hex'),$1,$2,$3,$4,1,1,$5,floor(extract(epoch FROM clock_timestamp()))::bigint,floor(extract(epoch FROM clock_timestamp()))::bigint+2)")
        .bind(f.account).bind(f.request.character_id).bind(runtime::tests::WORLD.parse::<Uuid>()?).bind(runtime::tests::CHANNEL.parse::<Uuid>()?).bind(f.request.attempt_ref).execute(&f.db.pool).await?;
    let mut writer = f.db.pool.begin().await?;
    let expires: i64 =
        sqlx::query_scalar("SELECT expires_at FROM native_recovery_handles FOR UPDATE")
            .fetch_one(&mut *writer)
            .await?;
    let mut reader = f.db.pool.begin().await?;
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *reader)
        .await?;
    let attempt = f.request.attempt_ref;
    let task = tokio::spawn(async move {
        protocol3::replace(
            &mut reader,
            Handles::On {
                lifetime_seconds: 3600,
                require_device_binding: false,
                devices_enabled: false,
            },
            attempt,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(2),async {
        loop {
            sqlx::query("SELECT pg_stat_clear_snapshot()").execute(&mut *writer).await?;
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE pid=$1 AND wait_event_type='Lock')").bind(pid).fetch_one(&mut *writer).await?;
            if waiting { break; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok::<_,sqlx::Error>(())
    }).await??;
    sqlx::query("SELECT pg_sleep(greatest(0,$1::double precision-extract(epoch FROM clock_timestamp())+0.05))").bind(expires as f64).execute(&mut *writer).await?;
    writer.commit().await?;
    assert!(
        task.await??.is_none(),
        "expired handle was returned after its lock wait"
    );
    f.close().await
}

/// Invalid rows before a live route must not hide it from listing, admission or recovery.
#[tokio::test]
async fn gaa_14_complete_candidates_admission_listing_and_recovery() -> TestResult {
    let f = Fixture::new().await?;
    let world: Uuid = runtime::tests::WORLD.parse()?;
    let channel: Uuid = runtime::tests::CHANNEL.parse()?;
    for index in 0..64_u128 {
        let id = Uuid::from_u128(0x019b0000000070008000000000000000 + index);
        let host = format!("earlier-{index}.example.test");
        let revision = grant::route_revision(1, world, id, &host, 7172, &host)?;
        sqlx::query("INSERT INTO game_channels(world_id,channel_id,channel_key,native_login_enabled,native_route_host,native_route_port,native_route_tls_server_name,native_route_version,native_route_revision) VALUES($1,$2,$3,$4,$5,7172,$5,1,$6)")
            .bind(world).bind(id).bind(if index % 3 == 0 { None } else { Some(format!("earlier-{index}")) }).bind(index % 3 != 1).bind(host).bind(if index % 3 == 2 { "invalid".to_owned() } else { revision }).execute(&f.db.pool).await?;
    }
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
            .fetch_one(&f.db.pool)
            .await?;
    let mut tx = f.db.pool.begin().await?;
    let runtime = &f.authority.issuance.runtime;
    let found = grant::candidates(&mut tx, runtime, world, now).await?;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].route.channel, channel);
    assert_eq!(
        grant::select3(&mut tx, runtime, world, Some(channel), now)
            .await?
            .0
            .channel,
        channel
    );
    assert_eq!(
        recovery::test_target(
            &mut tx,
            runtime,
            f.account,
            world,
            channel,
            f.request.character_id,
            now
        )
        .await
        .map_err(|e| format!("recovery target: {e:?}"))?,
        channel
    );
    tx.rollback().await?;
    // A valid duplicate after the old cutoff excludes both endpoints, even when disabled.
    let duplicate = Uuid::now_v7();
    let revision = grant::route_revision(
        1,
        world,
        duplicate,
        "node.example.test",
        7172,
        "node.example.test",
    )?;
    sqlx::query("INSERT INTO game_channels(world_id,channel_id,channel_key,native_login_enabled,native_route_host,native_route_port,native_route_tls_server_name,native_route_version,native_route_revision) VALUES($1,$2,'duplicate',false,'node.example.test',7172,'node.example.test',1,$3)").bind(world).bind(duplicate).bind(revision).execute(&f.db.pool).await?;
    let mut tx = f.db.pool.begin().await?;
    assert!(
        grant::candidates(&mut tx, runtime, world, now)
            .await?
            .is_empty()
    );
    assert_eq!(
        grant::select3(&mut tx, runtime, world, Some(channel), now)
            .await
            .err(),
        Some(Error::RouteUnavailable)
    );
    assert_eq!(
        recovery::test_target(
            &mut tx,
            runtime,
            f.account,
            world,
            channel,
            f.request.character_id,
            now
        )
        .await
        .err(),
        Some(recovery::RecoveryError::RouteUnavailable)
    );
    tx.rollback().await?;
    f.close().await
}

#[tokio::test]
async fn lk_signing_cold_and_expired_cache_with_sixteen_held_transactions() -> TestResult {
    let started = std::time::Instant::now();
    let f = Fixture::new().await?;
    let schema: String = sqlx::query_scalar("SELECT current_schema()")
        .fetch_one(&f.db.pool)
        .await?;
    let pool = PgPoolOptions::new()
        .max_connections(16)
        .after_connect(move |db, _| {
            let schema = schema.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(schema)
                    .execute(db)
                    .await?;
                Ok(())
            })
        })
        .connect(&std::env::var("PORTAL_TEST_DATABASE_URL")?)
        .await?;
    let settings = keys::Settings {
        enabled: true,
        key_purpose: "fresh_entry".into(),
        clock_uncertainty_seconds: 0,
    };
    let registry =
        keys::PublicTrustRegistry::new(pool.clone(), settings.clone(), f.directory.clone())?;
    let mut ring = keys::Keyring::create(settings, Memory::default())?;
    let key = ring.generate_next("sixteen-slot")?;
    registry.publish(&key).await?;
    sqlx::query("UPDATE native_game_signing_trust_key_versions SET trusted_at=trusted_at-interval '60 seconds'").execute(&pool).await?;
    let trust = registry.snapshot().await?;
    let at: i64 = sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
        .fetch_one(&pool)
        .await?;
    ring.activate("sixteen-slot", at as u64, &trust)?;
    let signer: Arc<dyn GrantSigner> = Arc::new(KeyringSigner::new(ring, registry));
    for expired in [false, true] {
        if expired {
            tokio::time::sleep(Duration::from_millis(2100)).await;
        }
        let barrier = Arc::new(tokio::sync::Barrier::new(16));
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..16 {
            // Reserve every slot before releasing the barrier. Signing refresh
            // has no spare pool capacity, exactly as in saturated admissions.
            let mut tx = pool.begin().await?;
            let barrier = barrier.clone();
            let signer = signer.clone();
            tasks.spawn(async move {
                barrier.wait().await;
                signer.prepare_on(&mut tx).await?;
                tx.commit().await.map_err(|_| Error::Unavailable)
            });
        }
        tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(result) = tasks.join_next().await {
                result??;
            }
            Ok::<_, Box<dyn std::error::Error>>(())
        })
        .await??;
    }
    pool.close().await;
    f.close().await?;
    eprintln!(
        "lk_signing_cold_and_expired_cache_with_sixteen_held_transactions duration: {:?}",
        started.elapsed()
    );
    Ok(())
}

async fn set_clock(pool: &sqlx::PgPool, at: i64) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE audit_expiry_clock SET instant=to_timestamp($1::double precision)")
        .bind(at)
        .execute(pool)
        .await?;
    Ok(())
}
async fn fresh_clock(f: &Fixture) -> Result<i64, Box<dyn std::error::Error>> {
    sqlx::raw_sql("CREATE TABLE audit_expiry_clock AS SELECT pg_catalog.clock_timestamp() AS instant;
        CREATE FUNCTION clock_timestamp() RETURNS timestamptz LANGUAGE SQL VOLATILE AS 'SELECT instant FROM audit_expiry_clock';
        CREATE FUNCTION now() RETURNS timestamptz LANGUAGE SQL STABLE AS 'SELECT instant FROM audit_expiry_clock';")
        .execute(&f.db.pool).await?;
    let at: i64 = sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
        .fetch_one(&f.db.pool)
        .await?;
    set_clock(&f.db.pool, at).await?;
    // Fixture setup already prepared clock queries. Re-resolve those function
    // names after installing the schema clock on every existing connection.
    let mut connections = Vec::new();
    for _ in 0..f.db.pool.options().get_max_connections() {
        let mut connection = f.db.pool.acquire().await?;
        sqlx::Connection::clear_cached_statements(&mut *connection).await?;
        connections.push(connection);
    }
    drop(connections);
    sqlx::query("UPDATE native_runtime_status_reports SET observed_at=$1")
        .bind(at)
        .execute(&f.db.pool)
        .await?;
    let observation = runtime::read(
        &f.db.pool,
        &f.authority.issuance.runtime,
        runtime::tests::WORLD.parse()?,
        runtime::tests::CHANNEL.parse()?,
        at,
    )
    .await
    .map_err(|e| format!("{e:?}"))?;
    assert_eq!(observation.state, runtime::EvidenceState::Fresh);
    Ok(at)
}

#[tokio::test]
async fn wave2_03_report_expires_while_assignment_locked() -> TestResult {
    let started = std::time::Instant::now();
    let mut f = Fixture::new().await?;
    f.authority.issuance.runtime.freshness_seconds = 1;
    let at = fresh_clock(&f).await?;
    let checkpoint = Arc::new(ExpiringSigner {
        inner: f.signer.clone(),
        pool: f.db.pool.clone(),
        at,
        reached: std::sync::atomic::AtomicBool::new(false),
        signed: std::sync::atomic::AtomicBool::new(false),
    });
    f.signer = checkpoint.clone();
    f.authority.issuance.signer = Some(f.signer.clone());
    let mut blocker = f.db.pool.begin().await?;
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await?;
    sqlx::query("SELECT world_id FROM native_scope_assignments FOR UPDATE")
        .execute(&mut *blocker)
        .await?;
    // Wait until admission reaches the assignment lock with fresh evidence.
    let db = f.db.pool.clone();
    let request = f.request.clone();
    let authority = f.authority.clone();
    let signer = f.signer.clone();
    let task = tokio::spawn(async move {
        store::admit(
            &db,
            &request,
            &Accounts,
            &authority,
            Some(signer.as_ref()),
            None,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid)) AND query LIKE 'SELECT world_id FROM native_scope_assignments%')")
                .bind(blocker_pid).fetch_one(&f.db.pool).await?;
            if waiting { return Ok::<_, sqlx::Error>(()); }
            tokio::task::yield_now().await;
        }
    }).await??;
    set_clock(&f.db.pool, at + 2).await?;
    blocker.commit().await?;
    let result = task.await?;
    assert!(
        !checkpoint.reached.load(std::sync::atomic::Ordering::SeqCst),
        "expired assignment evidence must be refused before signer preparation"
    );
    assert_eq!(result.err().map(|r| r.error), Some(Error::RouteUnavailable));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM native_admissions")
        .fetch_one(&f.db.pool)
        .await?;
    assert_eq!(count, 0);
    f.close().await?;
    eprintln!(
        "wave2_03_report_expires_while_assignment_locked duration: {:?}",
        started.elapsed()
    );
    Ok(())
}

async fn recovery_fixture(
    f: &Fixture,
) -> Result<(recovery::RecoveryRequest, RecoveryIssuer), Box<dyn std::error::Error>> {
    let raw = include_str!(
        "../../../../../docs/contracts/fixtures/native-gateway-protocol3-v1/recover-request.json"
    );
    let mut value: serde_json::Value = serde_json::from_str(raw)?;
    value["character_id"] = f.request.character_id.to_string().into();
    // pg_advisory_xact_lock is database-wide, so a shared fixture attempt_ref
    // would make parallel tests (each in its own schema) contend on one key.
    value["attempt_ref"] = Uuid::now_v7().to_string().into();
    let request = recovery::RecoveryRequest::decode(&serde_json::to_vec(&value)?, false)
        .map_err(|e| format!("{e:?}"))?;
    sqlx::query("INSERT INTO native_play_generations(account_id,generation) VALUES($1,1)")
        .bind(f.account)
        .execute(&f.db.pool)
        .await?;
    sqlx::query("INSERT INTO native_recovery_handles(handle_hash,account_id,character_id,world_id,channel_id,security_generation,play_generation,attempt_ref,issued_at,expires_at) VALUES($1,$2,$3,$4,$5,1,1,$6,1,9999999999)")
        .bind(&request.handle_hash[..]).bind(f.account).bind(request.character_id).bind(runtime::tests::WORLD.parse::<Uuid>()?).bind(runtime::tests::CHANNEL.parse::<Uuid>()?).bind(Uuid::now_v7()).execute(&f.db.pool).await?;
    let settings = keys::Settings {
        enabled: true,
        key_purpose: keys::RECOVERY_KEY_PURPOSE.into(),
        clock_uncertainty_seconds: 0,
    };
    let registry = keys::PublicTrustRegistry::new_scoped(
        f.db.pool.clone(),
        settings.clone(),
        keys::Scope::Recovery,
        f.directory.clone(),
    )?;
    let mut ring =
        keys::Keyring::create_scoped(settings, keys::Scope::Recovery, Memory::default())?;
    let key = ring.generate_next("recovery-wave2")?;
    registry
        .publish(&key)
        .await
        .map_err(|cause| format!("recovery fixture trust publication: {cause}"))?;
    sqlx::query("UPDATE native_game_signing_trust_key_versions SET trusted_at=trusted_at-interval '60 seconds'").execute(&f.db.pool).await?;
    let trust = registry
        .snapshot()
        .await
        .map_err(|cause| format!("recovery fixture trust snapshot: {cause}"))?;
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
            .fetch_one(&f.db.pool)
            .await?;
    ring.activate("recovery-wave2", u64::try_from(now)?, &trust)?;
    Ok((
        request,
        RecoveryIssuer {
            signer: Some(Arc::new(KeyringSigner::recovery(ring, registry))),
            projection_authority: "game".into(),
            ttl_seconds: 20,
            clock_uncertainty_seconds: 0,
        },
    ))
}

#[tokio::test]
async fn admission_with_missing_character_watermark_refuses_as_route_unavailable() -> TestResult {
    let f = Fixture::new().await?;
    sqlx::query("UPDATE account_character_feed SET highest_epoch='2',watermark_epoch=NULL,source_authority=NULL,complete_through=NULL,observed_at=NULL")
        .execute(&f.db.pool).await?;
    let result = store::admit(
        &f.db.pool,
        &f.request,
        &Accounts,
        &f.authority,
        Some(f.signer.as_ref()),
        None,
    )
    .await;
    assert_eq!(result.err().map(|r| r.error), Some(Error::RouteUnavailable));
    let used: bool = sqlx::query_scalar(
        "SELECT used_at IS NOT NULL FROM game_login_tickets WHERE ticket_hash=$1",
    )
    .bind(f.request.ticket_hash())
    .fetch_one(&f.db.pool)
    .await?;
    assert!(!used);
    f.close().await
}

#[derive(Debug)]
struct FeedAgingSigner {
    inner: Arc<dyn GrantSigner>,
    pool: sqlx::PgPool,
}

impl GrantSigner for FeedAgingSigner {
    fn prepare(&self) -> Future<'_, ()> {
        self.inner.prepare()
    }

    fn prepare_on<'a>(&'a self, db: &'a mut PgConnection) -> Future<'a, ()> {
        self.inner.prepare_on(db)
    }

    fn sign(&self, payload: &[u8], expires: u64, now: u64) -> Result<String, Error> {
        self.inner.sign(payload, expires, now)
    }

    fn sign_async<'a>(&'a self, payload: &'a [u8], expires: u64, now: u64) -> Future<'a, String> {
        Box::pin(async move {
            let token = self.inner.sign_async(payload, expires, now).await?;
            sqlx::query("UPDATE audit_expiry_clock SET instant=instant+interval '2 seconds'")
                .execute(&self.pool)
                .await
                .map_err(|_| Error::Unavailable)?;
            Ok(token)
        })
    }

    fn resign(&self, input: &str, expires: u64, now: u64) -> Result<String, Error> {
        self.inner.resign(input, expires, now)
    }

    fn resign_async<'a>(&'a self, input: &'a str, expires: u64, now: u64) -> Future<'a, String> {
        Box::pin(async move {
            let token = self.inner.resign_async(input, expires, now).await?;
            sqlx::query("UPDATE audit_expiry_clock SET instant=instant+interval '2 seconds'")
                .execute(&self.pool)
                .await
                .map_err(|_| Error::Unavailable)?;
            Ok(token)
        })
    }
}

#[tokio::test]
async fn recovery_refuses_when_character_watermark_ages_during_signing() -> TestResult {
    let f = Fixture::new().await?;
    let at = fresh_clock(&f).await?;
    let (request, mut issuer) = recovery_fixture(&f).await?;
    sqlx::query("UPDATE account_character_feed SET complete_through=$1::bigint-28,observed_at=$1")
        .bind(at)
        .execute(&f.db.pool)
        .await?;
    issuer.signer = Some(Arc::new(FeedAgingSigner {
        inner: issuer.signer.take().ok_or("signer")?,
        pool: f.db.pool.clone(),
    }));
    let runtime = runtime::Settings {
        freshness_seconds: 60,
        ..f.authority.issuance.runtime.clone()
    };
    // Exercise the watermark fence independently of the HTTP deadline.
    let result = store::finish_attempt(
        tokio::time::Instant::now() + Duration::from_secs(30),
        recovery::prepare_recovery(&f.db.pool, &request, &Accounts, &issuer, &runtime),
    )
    .await;
    let aged: bool = sqlx::query_scalar("SELECT extract(epoch FROM instant)-complete_through > 29 FROM audit_expiry_clock, account_character_feed")
        .fetch_one(&f.db.pool).await?;
    assert!(
        aged,
        "the watermark must age after the signer produces the grant: {result:?}"
    );
    assert_eq!(
        result.err().map(|r| r.error),
        Some(recovery::RecoveryError::RouteUnavailable)
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM native_recoveries")
        .fetch_one(&f.db.pool)
        .await?;
    assert_eq!(count, 0);
    f.close().await
}

#[tokio::test]
async fn wave2_01_unrelated_account_lock_does_not_block_recovery() -> TestResult {
    let started = std::time::Instant::now();
    let f = Fixture::new().await?;
    let (request, issuer) = recovery_fixture(&f).await?;
    let other = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,password_hash,status,locale) VALUES($1,$2,'test-only','active','en')").bind(other).bind(format!("{other}@example.test")).execute(&f.db.pool).await?;
    let mut blocker = f.db.pool.begin().await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(other)
        .execute(&mut *blocker)
        .await?;
    // recover() sets lock_timeout=2s, so waiting on B's row lock returns an
    // error that the is_ok assertions reject. The outer guard only bounds a hang
    // and stays above that lock timeout so CI load cannot cause a false failure.
    const RECOVERY_GUARD: Duration = Duration::from_secs(10);
    let response = tokio::time::timeout(
        RECOVERY_GUARD,
        recovery::recover(
            &f.db.pool,
            &request,
            &Accounts,
            &issuer,
            &f.authority.issuance.runtime,
        ),
    )
    .await?;
    assert!(response.is_ok(), "{response:?}");
    // Retry authentication must also stay independent of B.
    let retry = tokio::time::timeout(
        RECOVERY_GUARD,
        recovery::recover(
            &f.db.pool,
            &request,
            &Accounts,
            &issuer,
            &f.authority.issuance.runtime,
        ),
    )
    .await?;
    assert!(retry.is_ok(), "{retry:?}");
    blocker.rollback().await?;
    f.close().await?;
    eprintln!(
        "wave2_01_unrelated_account_lock_does_not_block_recovery duration: {:?}",
        started.elapsed()
    );
    Ok(())
}

fn http_app(
    f: &Fixture,
    recovery: Option<RecoveryIssuer>,
    require_device_binding: bool,
) -> Result<axum::Router, Box<dyn std::error::Error>> {
    let handles = if recovery.is_some() {
        Handles::On {
            lifetime_seconds: 3600,
            require_device_binding,
            devices_enabled: true,
        }
    } else {
        Handles::Off
    };
    use sha2::{Digest, Sha256};
    let path = f.directory.join("service-digest");
    std::fs::write(&path, hex::encode(Sha256::digest(b"wave2-test-service")))?;
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    Ok(http::router(
        f.db.pool.clone(),
        AdmissionConfig {
            enabled: true,
            tokens: Some(ServiceTokens::from_files(&path, None)?),
            protocol3: Some(Protocol3 {
                runtime: f.authority.issuance.runtime.clone(),
                handles,
            }),
            recovery,
            ..AdmissionConfig::default()
        },
        Arc::new(Accounts),
        Arc::new(f.authority.clone()),
    ))
}

#[tokio::test]
async fn wave2_02_revoke_deadline_covers_row_lock() -> TestResult {
    let started = std::time::Instant::now();
    let f = Fixture::new().await?;
    let (request, _) = recovery_fixture(&f).await?;
    let app = http_app(&f, None, false)?;
    let mut blocker = f.db.pool.begin().await?;
    sqlx::query("SELECT handle_hash FROM native_recovery_handles WHERE handle_hash=$1 FOR UPDATE")
        .bind(&request.handle_hash[..])
        .execute(&mut *blocker)
        .await?;
    let body = include_bytes!(
        "../../../../../docs/contracts/fixtures/native-gateway-protocol3-v1/recover-revoke-request.json"
    );
    let req = axum::http::Request::post("/internal/v1/game-auth/native-recoveries/revoke")
        .header("authorization", "Bearer wave2-test-service")
        .body(axum::body::Body::from(body.as_slice()))?;
    let response = tokio::time::timeout(Duration::from_secs(6), app.oneshot(req)).await??;
    assert_eq!(
        response.status(),
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    );
    let mut slots = Vec::new();
    // The blocker owns one of six connections. Every remaining slot must be
    // reusable before it releases the handle lock.
    for _ in 0..5 {
        slots.push(tokio::time::timeout(Duration::from_secs(1), f.db.pool.acquire()).await??);
    }
    drop(slots);
    blocker.rollback().await?;
    f.close().await?;
    eprintln!(
        "wave2_02_revoke_deadline_covers_row_lock duration: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn wave2_02_incomplete_bodies_have_absolute_deadline() -> TestResult {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let started = std::time::Instant::now();
    let f = Fixture::new().await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let app = http_app(&f, None, false)?;
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    for path in [
        "native-admissions",
        "native-recoveries",
        "native-recoveries/revoke",
    ] {
        let mut stream = tokio::net::TcpStream::connect(addr).await?;
        stream.write_all(format!("POST /internal/v1/game-auth/{path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer wave2-test-service\r\nContent-Length: 100\r\n\r\n{{").as_bytes()).await?;
        let mut bytes = [0; 1024];
        let size = tokio::time::timeout(Duration::from_secs(6), stream.read(&mut bytes)).await??;
        assert!(std::str::from_utf8(&bytes[..size])?.starts_with("HTTP/1.1 503"));
    }
    server.abort();
    f.close().await?;
    eprintln!(
        "wave2_02_incomplete_bodies_have_absolute_deadline duration: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[derive(Debug)]
struct StalledStorage {
    memory: Memory,
    stall: Arc<std::sync::atomic::AtomicBool>,
    entered: tokio::sync::mpsc::Sender<std::time::Instant>,
}
impl keys::KeyStorage for StalledStorage {
    fn load(&self) -> Result<Option<Zeroizing<Vec<u8>>>, keys::KeyError> {
        self.memory.load()
    }
    fn save(&self, bytes: &[u8]) -> Result<(), keys::KeyError> {
        if self.stall.load(std::sync::atomic::Ordering::SeqCst) {
            let _ = self.entered.try_send(std::time::Instant::now());
            std::thread::sleep(Duration::from_secs(6));
        }
        self.memory.save(bytes)
    }
}

#[tokio::test(flavor = "current_thread")]
async fn wave2_05_stalled_custody_preserves_timer_and_request_deadline() -> TestResult {
    let started = std::time::Instant::now();
    let mut f = Fixture::new().await?;
    let stall = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (entered, mut storage_start) = tokio::sync::mpsc::channel(1);
    let settings = keys::Settings {
        enabled: true,
        key_purpose: "fresh_entry".into(),
        clock_uncertainty_seconds: 0,
    };
    let registry =
        keys::PublicTrustRegistry::new(f.db.pool.clone(), settings.clone(), f.directory.clone())?;
    let mut ring = keys::Keyring::create(
        settings,
        StalledStorage {
            memory: Memory::default(),
            stall: stall.clone(),
            entered,
        },
    )?;
    let key = ring.generate_next("stalled-custody")?;
    registry.publish(&key).await?;
    sqlx::query("UPDATE native_game_signing_trust_key_versions SET trusted_at=trusted_at-interval '60 seconds'").execute(&f.db.pool).await?;
    let trust = registry.snapshot().await?;
    ring.activate(
        "stalled-custody",
        runtime::now().map_err(runtime::tests::TestError::from)? as u64,
        &trust,
    )?;
    f.signer = Arc::new(KeyringSigner::new(ring, registry));
    f.authority.issuance.signer = Some(f.signer.clone());
    stall.store(true, std::sync::atomic::Ordering::SeqCst);
    let clock = std::time::Instant::now();
    let concurrent = f.signer.clone();
    let timer = tokio::spawn(async move {
        let entered = tokio::time::timeout(Duration::from_secs(5), storage_start.recv())
            .await
            .map_err(|_| "admission did not enter custody storage")?
            .ok_or("custody storage dropped before the write")?;
        // Another request prepares while the first holds the custody mutex.
        concurrent
            .prepare()
            .await
            .map_err(|error| error.to_string())?;
        // Valid now, so only its undurable expiry can hold this request back.
        let now = runtime::now().map_err(|error| format!("{error:?}"))? as u64;
        assert!(
            tokio::time::timeout(
                Duration::from_millis(250),
                concurrent.sign_async(b"{}", now + 20, now)
            )
            .await
            .is_err(),
            "signing past the durable expiry must await the custody write"
        );
        Ok::<_, String>(entered.elapsed())
    });
    let result = store::admit(
        &f.db.pool,
        &f.request,
        &Accounts,
        &f.authority,
        Some(f.signer.as_ref()),
        None,
    )
    .await;
    assert!(
        timer.await?? < Duration::from_secs(1),
        "storage blocked the sole Tokio worker"
    );
    assert!(clock.elapsed() < Duration::from_millis(5600));
    assert_eq!(result.err().map(|r| r.error), Some(Error::Unavailable));
    // Let the already running durable write finish before deleting test storage.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    f.close().await?;
    eprintln!(
        "wave2_05_stalled_custody_preserves_timer_and_request_deadline duration: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[derive(Debug)]
struct ExpiringSigner {
    inner: Arc<dyn GrantSigner>,
    pool: sqlx::PgPool,
    at: i64,
    reached: std::sync::atomic::AtomicBool,
    signed: std::sync::atomic::AtomicBool,
}
impl GrantSigner for ExpiringSigner {
    fn prepare(&self) -> Future<'_, ()> {
        Box::pin(async move {
            self.inner.prepare().await?;
            // Selection already accepted Fresh evidence. Expire it exactly at
            // the signer refresh checkpoint, before issuance revalidation.
            self.reached
                .store(true, std::sync::atomic::Ordering::SeqCst);
            set_clock(&self.pool, self.at + 2)
                .await
                .map_err(|_| Error::Unavailable)
        })
    }
    fn sign(&self, payload: &[u8], expires: u64, now: u64) -> Result<String, Error> {
        self.signed.store(true, std::sync::atomic::Ordering::SeqCst);
        self.inner.sign(payload, expires, now)
    }
    fn resign(&self, input: &str, expires: u64, now: u64) -> Result<String, Error> {
        self.inner.resign(input, expires, now)
    }
}

#[tokio::test]
async fn wave2_03_report_rechecked_after_trust_refresh() -> TestResult {
    let started = std::time::Instant::now();
    let mut f = Fixture::new().await?;
    f.authority.issuance.runtime.freshness_seconds = 1;
    let at = fresh_clock(&f).await?;
    let signer = Arc::new(ExpiringSigner {
        inner: f.signer.clone(),
        pool: f.db.pool.clone(),
        at,
        reached: std::sync::atomic::AtomicBool::new(false),
        signed: std::sync::atomic::AtomicBool::new(false),
    });
    f.signer = signer.clone();
    f.authority.issuance.signer = Some(f.signer.clone());
    let result = store::admit(
        &f.db.pool,
        &f.request,
        &Accounts,
        &f.authority,
        Some(f.signer.as_ref()),
        None,
    )
    .await;
    assert!(signer.reached.load(std::sync::atomic::Ordering::SeqCst));
    assert!(
        !signer.signed.load(std::sync::atomic::Ordering::SeqCst),
        "expired evidence must be refused immediately after trust refresh"
    );
    assert_eq!(result.err().map(|r| r.error), Some(Error::RouteUnavailable));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM native_admissions")
        .fetch_one(&f.db.pool)
        .await?;
    assert_eq!(count, 0);
    f.close().await?;
    eprintln!(
        "wave2_03_report_rechecked_after_trust_refresh duration: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[derive(Debug)]
struct SlowResigner(Arc<dyn GrantSigner>);
impl GrantSigner for SlowResigner {
    fn prepare(&self) -> Future<'_, ()> {
        self.0.prepare()
    }
    fn prepare_on<'a>(&'a self, db: &'a mut PgConnection) -> Future<'a, ()> {
        self.0.prepare_on(db)
    }
    fn sign(&self, payload: &[u8], expires: u64, now: u64) -> Result<String, Error> {
        self.0.sign(payload, expires, now)
    }
    fn resign(&self, input: &str, expires: u64, now: u64) -> Result<String, Error> {
        self.0.resign(input, expires, now)
    }
    fn resign_async<'a>(&'a self, input: &'a str, expires: u64, now: u64) -> Future<'a, String> {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            self.0.resign_async(input, expires, now).await
        })
    }
}

#[tokio::test]
async fn wave3_01_recovery_replay_expires_during_resigning() -> TestResult {
    let started = std::time::Instant::now();
    let f = Fixture::new().await?;
    let (request, mut issuer) = recovery_fixture(&f).await?;
    let first = recovery::recover(
        &f.db.pool,
        &request,
        &Accounts,
        &issuer,
        &f.authority.issuance.runtime,
    )
    .await;
    assert!(first.is_ok(), "{first:?}");
    issuer.signer = Some(Arc::new(SlowResigner(
        issuer.signer.take().ok_or("signer")?,
    )));
    sqlx::query("UPDATE native_recoveries SET expires_at_ms=floor(extract(epoch FROM clock_timestamp())*1000)::bigint+1500")
        .execute(&f.db.pool).await?;
    let result = recovery::recover(
        &f.db.pool,
        &request,
        &Accounts,
        &issuer,
        &f.authority.issuance.runtime,
    )
    .await;
    assert_eq!(
        result.err().map(|r| r.error),
        Some(recovery::RecoveryError::GrantExpired)
    );
    f.close().await?;
    eprintln!(
        "wave3_01_recovery_replay_expires_during_resigning duration: {:?}",
        started.elapsed()
    );
    Ok(())
}

async fn replacement_requires_current_device_eligibility(devices_enabled: bool) -> TestResult {
    let started = std::time::Instant::now();
    let f = Fixture::new().await?;
    use base64::Engine;
    use sha2::Digest;
    let public_key = ed25519_dalek::SigningKey::from_bytes(&[7; 32])
        .verifying_key()
        .to_bytes();
    let thumbprint =
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(public_key));
    let family: Uuid = sqlx::query_scalar("INSERT INTO device_sessions(id,account_id,client_id,enrollment_token_id,game_generation,native_generation,absolute_expires_at,idle_expires_at,device_public_key,device_key_thumbprint) VALUES(uuidv7(),$1,uuidv7(),'wave3-test',1,1,9999999999,9999999999,$2,$3) RETURNING id")
        .bind(f.account).bind(&public_key[..]).bind(&thumbprint).fetch_one(&f.db.pool).await?;
    sqlx::query("UPDATE game_login_tickets SET device_family_id=$1 WHERE ticket_hash=$2")
        .bind(family)
        .bind(f.request.ticket_hash())
        .execute(&f.db.pool)
        .await?;
    let mut request = f.request.clone();
    request.protocol = 3;
    let mut settings = Protocol3 {
        runtime: f.authority.issuance.runtime.clone(),
        handles: Handles::On {
            lifetime_seconds: 3600,
            require_device_binding: true,
            devices_enabled: true,
        },
    };
    let first = store::admit(
        &f.db.pool,
        &request,
        &Accounts,
        &f.authority,
        Some(f.signer.as_ref()),
        Some(&settings),
    )
    .await
    .map_err(|e| format!("{e:?}"))?;
    assert!(!serde_json::from_slice::<serde_json::Value>(&first)?["recovery"].is_null());
    settings.handles = Handles::On {
        lifetime_seconds: 3600,
        require_device_binding: true,
        devices_enabled,
    };
    if devices_enabled {
        sqlx::query("UPDATE device_sessions SET idle_expires_at=1 WHERE id=$1")
            .bind(family)
            .execute(&f.db.pool)
            .await?;
    }
    let replay = store::admit(
        &f.db.pool,
        &request,
        &Accounts,
        &f.authority,
        Some(f.signer.as_ref()),
        Some(&settings),
    )
    .await
    .map_err(|e| format!("{e:?}"))?;
    assert!(serde_json::from_slice::<serde_json::Value>(&replay)?["recovery"].is_null());
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM native_recovery_handles WHERE attempt_ref=$1")
            .bind(request.attempt_ref)
            .fetch_one(&f.db.pool)
            .await?;
    assert_eq!(count, 1);
    f.close().await?;
    eprintln!(
        "wave3_02_replacement_requires_current_device_eligibility devices_enabled={devices_enabled} duration: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn wave3_02_replacement_refuses_disabled_devices() -> TestResult {
    replacement_requires_current_device_eligibility(false).await
}
#[tokio::test]
async fn wave3_02_replacement_refuses_idle_expired_family() -> TestResult {
    replacement_requires_current_device_eligibility(true).await
}

/// Pauses protocol 3 issuance in signer preparation, after selection.
#[derive(Debug)]
struct PausingSigner {
    inner: Arc<dyn GrantSigner>,
    reached: Arc<tokio::sync::Notify>,
    resume: Arc<tokio::sync::Notify>,
}
impl GrantSigner for PausingSigner {
    fn prepare(&self) -> Future<'_, ()> {
        self.inner.prepare()
    }
    fn prepare_on<'a>(&'a self, db: &'a mut PgConnection) -> Future<'a, ()> {
        Box::pin(async move {
            self.reached.notify_one();
            self.resume.notified().await;
            self.inner.prepare_on(db).await
        })
    }
    fn sign(&self, payload: &[u8], expires: u64, now: u64) -> Result<String, Error> {
        self.inner.sign(payload, expires, now)
    }
    fn resign(&self, input: &str, expires: u64, now: u64) -> Result<String, Error> {
        self.inner.resign(input, expires, now)
    }
}

async fn add_fresh_gamma(f: &mut Fixture, world: Uuid) -> TestResult {
    // A third, fresh candidate C keeps the response's channel list non-empty.
    let third = Uuid::now_v7();
    let third_revision = grant::route_revision(
        1,
        world,
        third,
        "gamma.example.test",
        7172,
        "gamma.example.test",
    )?;
    for peer in &mut f.authority.issuance.runtime.peers {
        peer.scopes.push((world, third));
    }
    sqlx::query("INSERT INTO native_scope_assignments (world_id,channel_id,assignment_epoch,ownership_generation,node_identity,assigned_at) VALUES ($1,$2,1,1,'node',0)")
        .bind(world).bind(third).execute(&f.db.pool).await?;
    sqlx::query("INSERT INTO game_channels(world_id,channel_id,channel_key,native_login_enabled,native_route_host,native_route_port,native_route_tls_server_name,native_route_version,native_route_revision) VALUES($1,$2,'gamma',true,'gamma.example.test',7172,'gamma.example.test',1,$3)")
        .bind(world).bind(third).bind(&third_revision).execute(&f.db.pool).await?;
    let at: i64 = sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
        .fetch_one(&f.db.pool)
        .await?;
    let mut report = runtime::tests::value("1", at).map_err(runtime::tests::TestError::from)?;
    if let oteryn_internal_api::canonical::Value::Object(fields) = &mut report {
        for (name, value) in fields {
            match name.as_str() {
                "route_revision" => {
                    *value = oteryn_internal_api::canonical::Value::String(third_revision.clone())
                }
                "channel_id" => {
                    *value = oteryn_internal_api::canonical::Value::String(third.to_string())
                }
                _ => {}
            }
        }
    }
    let report = runtime::Report::decode(&report).map_err(|s| format!("report: {s}"))?;
    assert_eq!(
        runtime::ingest(&f.db.pool, "node", &report).await,
        Ok("accepted")
    );
    Ok(())
}

/// Round 4 `grant.rs:698`: protocol 3 selected and share-locked A, then waited
/// in signer preparation; a route write gives another record A's endpoint and
/// commits. A shared endpoint routes nowhere (§19.2.3 M1), so no grant is
/// signed for A.
#[tokio::test]
async fn r4_protocol3_refuses_an_endpoint_shared_after_selection() -> TestResult {
    let mut f = Fixture::new().await?;
    let world: Uuid = runtime::tests::WORLD.parse()?;
    let reached = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Notify::new());
    let signer: Arc<dyn GrantSigner> = Arc::new(PausingSigner {
        inner: f.signer.clone(),
        reached: reached.clone(),
        resume: resume.clone(),
    });
    f.authority.issuance.signer = Some(signer.clone());
    add_fresh_gamma(&mut f, world).await?;
    let mut request = f.request.clone();
    request.protocol = 3;
    let settings = Protocol3 {
        runtime: f.authority.issuance.runtime.clone(),
        handles: Handles::Off,
    };
    let route = async {
        reached.notified().await;
        // As seed::route: a new channel record takes A's endpoint and commits
        // without waiting on A's share lock.
        let other = Uuid::now_v7();
        let revision = grant::route_revision(
            1,
            world,
            other,
            "node.example.test",
            7172,
            "node.example.test",
        )?;
        sqlx::query("INSERT INTO game_channels(world_id,channel_id,channel_key,native_login_enabled,native_route_host,native_route_port,native_route_tls_server_name,native_route_version,native_route_revision) VALUES($1,$2,'beta',true,'node.example.test',7172,'node.example.test',1,$3)")
            .bind(world).bind(other).bind(revision).execute(&f.db.pool).await?;
        resume.notify_one();
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    let (result, written) = tokio::join!(
        tokio::time::timeout(
            Duration::from_secs(10),
            store::admit(
                &f.db.pool,
                &request,
                &Accounts,
                &f.authority,
                Some(signer.as_ref()),
                Some(&settings),
            ),
        ),
        route
    );
    written?;
    assert_eq!(
        result?.err().map(|r| r.error),
        Some(Error::RouteUnavailable)
    );
    f.close().await
}

async fn delay_commit(pool: &sqlx::PgPool, trigger: &'static str) -> TestResult {
    sqlx::query("CREATE FUNCTION delay_commit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_sleep(6); RETURN NEW; END $$").execute(pool).await?;
    sqlx::query(trigger).execute(pool).await?;
    Ok(())
}

#[tokio::test]
async fn admission_commit_deadline() -> TestResult {
    let f = Fixture::new().await?;
    delay_commit(&f.db.pool,"CREATE CONSTRAINT TRIGGER delay_commit AFTER INSERT ON native_admissions DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION delay_commit()").await?;
    let result = store::admit(
        &f.db.pool,
        &f.request,
        &Accounts,
        &f.authority,
        Some(f.signer.as_ref()),
        None,
    )
    .await;
    assert_eq!(
        result.err().map(|r| r.error),
        Some(Error::ReconciliationRequired)
    );
    // Wait for the issuing transaction to release its attempt lock, then
    // verify PostgreSQL committed the row after the caller timed out.
    let mut check = f.db.pool.begin().await?;
    store::lock(&mut check, f.request.attempt_ref.as_bytes()).await?;
    let committed: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM native_admissions WHERE attempt_ref=$1)")
            .bind(f.request.attempt_ref)
            .fetch_one(&mut *check)
            .await?;
    assert!(committed);
    check.rollback().await?;
    f.close().await
}

#[tokio::test]
async fn recovery_commit_deadline() -> TestResult {
    let f = Fixture::new().await?;
    let (request, issuer) = recovery_fixture(&f).await?;
    delay_commit(&f.db.pool,"CREATE CONSTRAINT TRIGGER delay_commit AFTER INSERT ON native_recoveries DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION delay_commit()").await?;
    let result = recovery::recover(
        &f.db.pool,
        &request,
        &Accounts,
        &issuer,
        &f.authority.issuance.runtime,
    )
    .await;
    assert_eq!(
        result.err().map(|r| r.error),
        Some(recovery::RecoveryError::ReconciliationRequired)
    );
    // Wait for the issuing transaction to release its attempt lock, then
    // verify PostgreSQL committed the row after the caller timed out.
    let mut check = f.db.pool.begin().await?;
    store::lock(&mut check, request.attempt_ref.as_bytes()).await?;
    let committed: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM native_recoveries WHERE attempt_ref=$1)")
            .bind(request.attempt_ref)
            .fetch_one(&mut *check)
            .await?;
    assert!(committed);
    check.rollback().await?;
    f.close().await
}

#[tokio::test]
async fn ipv6_endpoint_collision() -> TestResult {
    let f = Fixture::with_host("2001:db8::1").await?;
    let world = runtime::tests::WORLD.parse()?;
    let mut conn = f.db.pool.acquire().await?;
    let at = store::now(&mut conn).await? / 1000;
    let candidate = grant::candidates(&mut conn, &f.authority.issuance.runtime, world, at)
        .await?
        .pop()
        .ok_or("fixture must have an eligible channel")?;
    let other = Uuid::now_v7();
    let host = "2001:0db8:0000:0000:0000:0000:0000:0001";
    let tls = "node.example.test";
    let revision = grant::route_revision(1, world, other, host, 7172, tls)?;
    sqlx::query("INSERT INTO game_channels(world_id,channel_id,channel_key,native_login_enabled,native_route_host,native_route_port,native_route_tls_server_name,native_route_version,native_route_revision) VALUES ($1,$2,'other',true,$3,7172,$4,1,$5)").bind(world).bind(other).bind(host).bind(tls).bind(revision).execute(&f.db.pool).await?;
    assert!(
        grant::candidates(&mut conn, &f.authority.issuance.runtime, world, at)
            .await?
            .is_empty(),
        "shared IPv6 endpoint remained eligible"
    );
    assert_eq!(
        grant::unshared(
            &mut conn,
            world,
            candidate.route.channel,
            &candidate.route.endpoint
        )
        .await,
        Err(Error::RouteUnavailable)
    );
    drop(conn);
    f.close().await
}

async fn publish_beta(
    db: &mut PgConnection,
    world: Uuid,
    channel: Uuid,
    host: &str,
) -> Result<(), Error> {
    let revision = grant::route_revision(1, world, channel, host, 7172, host)?;
    sqlx::query("INSERT INTO game_channels(world_id,channel_id,channel_key,native_login_enabled,native_route_host,native_route_port,native_route_tls_server_name,native_route_version,native_route_revision) VALUES($1,$2,'beta',true,$3,7172,$3,1,$4) ON CONFLICT (world_id,channel_id) DO UPDATE SET native_route_host=excluded.native_route_host,native_route_tls_server_name=excluded.native_route_tls_server_name,native_route_revision=excluded.native_route_revision")
        .bind(world).bind(channel).bind(host).bind(revision).execute(db).await.map_err(|_| Error::Unavailable)?;
    Ok(())
}

#[tokio::test]
async fn grant_waits_for_world_route_publication() -> TestResult {
    let f = Fixture::new().await?;
    let world: Uuid = runtime::tests::WORLD.parse()?;
    let mut request = f.request.clone();
    request.protocol = 3;
    let settings = Protocol3 {
        runtime: f.authority.issuance.runtime.clone(),
        handles: Handles::Off,
    };
    {
        let mut publisher = f.db.pool.begin().await?;
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *publisher)
            .await?;
        grant::lock_route_publication(&mut publisher, world).await?;
        publish_beta(&mut publisher, world, Uuid::now_v7(), "node.example.test").await?;

        let grant = store::prepare_admission(
            &f.db.pool,
            &request,
            &Accounts,
            &f.authority,
            Some(f.signer.as_ref()),
            Some(&settings),
        );
        tokio::pin!(grant);
        let waiting = async {
            loop {
                let blocked: bool = sqlx::query_scalar("SELECT EXISTS (SELECT FROM pg_stat_activity WHERE application_name = (SELECT application_name FROM pg_stat_activity WHERE pid=$1) AND $1 = ANY(pg_blocking_pids(pid)))")
                    .bind(pid).fetch_one(&f.db.pool).await?;
                if blocked {
                    return Ok::<_, sqlx::Error>(());
                }
                tokio::task::yield_now().await;
            }
        };
        tokio::select! {
            result = &mut grant => {
                assert!(result.is_err(), "grant prepared while publication was still open");
                return Err("grant refused before the publication committed".into());
            }
            result = tokio::time::timeout(Duration::from_secs(2), waiting) => result??,
        }
        publisher.commit().await?;
        assert_eq!(
            grant.await.err().map(|r| r.error),
            Some(Error::RouteUnavailable)
        );
    }
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM native_admissions WHERE attempt_ref=$1")
            .bind(request.attempt_ref)
            .fetch_one(&f.db.pool)
            .await?;
    assert_eq!(rows, 0);
    f.close().await
}

#[tokio::test]
async fn replay_refuses_shared_endpoint() -> TestResult {
    let mut f = Fixture::new().await?;
    let world = runtime::tests::WORLD.parse()?;
    add_fresh_gamma(&mut f, world).await?;
    let beta = Uuid::now_v7();
    let mut db = f.db.pool.acquire().await?;
    publish_beta(&mut db, world, beta, "beta.example.test").await?;
    f.request.protocol = 3;
    f.request.channel_id = Some(runtime::tests::CHANNEL.parse()?);
    let settings = Protocol3 {
        runtime: f.authority.issuance.runtime.clone(),
        handles: Handles::Off,
    };
    let admit = || {
        store::admit(
            &f.db.pool,
            &f.request,
            &Accounts,
            &f.authority,
            Some(f.signer.as_ref()),
            Some(&settings),
        )
    };
    assert!(admit().await.is_ok());
    publish_beta(&mut db, world, beta, "node.example.test").await?;
    drop(db);
    assert_eq!(
        admit().await.err().map(|r| r.error),
        Some(Error::RouteUnavailable)
    );
    f.close().await
}

#[derive(Debug)]
enum PreparationChange {
    ShareEndpoint(Uuid),
    AgeWatermark,
}
#[derive(Debug)]
struct ChangingSigner(Arc<dyn GrantSigner>, PreparationChange);
impl GrantSigner for ChangingSigner {
    fn prepare(&self) -> Future<'_, ()> {
        self.0.prepare()
    }
    fn prepare_on<'a>(&'a self, db: &'a mut PgConnection) -> Future<'a, ()> {
        Box::pin(async move {
            match self.1 {
                PreparationChange::ShareEndpoint(world) => {
                    publish_beta(db, world, Uuid::now_v7(), "node.example.test").await?
                }
                PreparationChange::AgeWatermark => {
                    sqlx::query("UPDATE account_character_feed SET complete_through=floor(extract(epoch FROM transaction_timestamp()))-31 WHERE id=1").execute(&mut *db).await.map_err(|_| Error::Unavailable)?;
                }
            }
            self.0.prepare_on(db).await
        })
    }
    fn sign(&self, payload: &[u8], expires: u64, now: u64) -> Result<String, Error> {
        self.0.sign(payload, expires, now)
    }
    fn resign(&self, input: &str, expires: u64, now: u64) -> Result<String, Error> {
        self.0.resign(input, expires, now)
    }
}

#[tokio::test]
async fn recovery_refuses_shared_endpoint_after_selection() -> TestResult {
    let f = Fixture::new().await?;
    let (request, mut issuer) = recovery_fixture(&f).await?;
    issuer.signer = Some(Arc::new(ChangingSigner(
        issuer.signer.take().ok_or("missing recovery signer")?,
        PreparationChange::ShareEndpoint(runtime::tests::WORLD.parse()?),
    )));
    let result = recovery::recover(
        &f.db.pool,
        &request,
        &Accounts,
        &issuer,
        &f.authority.issuance.runtime,
    )
    .await;
    assert_eq!(
        result.err().map(|r| r.error),
        Some(recovery::RecoveryError::RouteUnavailable)
    );
    f.close().await
}
#[tokio::test]
async fn admission_refuses_stale_watermark_after_preparation() -> TestResult {
    let mut f = Fixture::new().await?;
    f.authority.issuance.signer = Some(Arc::new(ChangingSigner(
        f.signer.clone(),
        PreparationChange::AgeWatermark,
    )));
    let result = store::admit(
        &f.db.pool,
        &f.request,
        &Accounts,
        &f.authority,
        Some(f.signer.as_ref()),
        None,
    )
    .await;
    assert_eq!(result.err().map(|r| r.error), Some(Error::RouteUnavailable));
    f.close().await
}

#[tokio::test]
async fn recovery_http_refuses_handle_or_device_expiring_during_signing_and_replay() -> TestResult {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    for bound_device in [false, true] {
        let f = Fixture::new().await?;
        let at = fresh_clock(&f).await?;
        let (request, mut issuer) = recovery_fixture(&f).await?;
        let mut body: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../../docs/contracts/fixtures/native-gateway-protocol3-v1/recover-request.json"
        ))?;
        body["character_id"] = request.character_id.to_string().into();
        body["attempt_ref"] = request.attempt_ref.to_string().into();
        if bound_device {
            use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
            use ed25519_dalek::{Signer, SigningKey};
            use sha2::{Digest, Sha256};
            let key = SigningKey::from_bytes(&[7; 32]);
            let public_key = key.verifying_key().to_bytes();
            let thumbprint = URL_SAFE_NO_PAD.encode(Sha256::digest(public_key));
            let family: Uuid = sqlx::query_scalar("INSERT INTO device_sessions(id,account_id,client_id,enrollment_token_id,game_generation,native_generation,absolute_expires_at,idle_expires_at,device_public_key,device_key_thumbprint) VALUES(uuidv7(),$1,uuidv7(),'recovery-expiry',1,1,$2::bigint+100,$2::bigint+1,$3,$4) RETURNING id")
                .bind(f.account).bind(at).bind(&public_key[..]).bind(&thumbprint).fetch_one(&f.db.pool).await?;
            sqlx::query("UPDATE native_recovery_handles SET device_family_id=$1, device_key_thumbprint=$2 WHERE handle_hash=$3")
                .bind(family).bind(&thumbprint).bind(&request.handle_hash[..]).execute(&f.db.pool).await?;
            let handle_hash: String = request
                .handle_hash
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            let proof_input = serde_json::json!({
                "attempt_ref": request.attempt_ref,
                "character_id": request.character_id,
                "device_key_thumbprint": thumbprint,
                "purpose": "oteryn-native-recovery-pop-v1",
                "recovery_handle_sha256": handle_hash,
            });
            let signature = key.sign(&serde_json::to_vec(&proof_input)?);
            body["device_proof"] = serde_json::json!({
                "kid": thumbprint,
                "sig": URL_SAFE_NO_PAD.encode(signature.to_bytes()),
            });
        } else {
            sqlx::query(
                "UPDATE native_recovery_handles SET expires_at=$1::bigint+1 WHERE handle_hash=$2",
            )
            .bind(at)
            .bind(&request.handle_hash[..])
            .execute(&f.db.pool)
            .await?;
        }
        let body = serde_json::to_vec(&body)?;
        let fast = http_app(&f, Some(issuer.clone()), bound_device)?;
        issuer.signer = Some(Arc::new(FeedAgingSigner {
            inner: issuer.signer.take().ok_or("signer")?,
            pool: f.db.pool.clone(),
        }));
        let slow = http_app(&f, Some(issuer), bound_device)?;
        let recover = |app: axum::Router| {
            Ok::<_, axum::http::Error>(
                app.oneshot(
                    Request::post("/internal/v1/game-auth/native-recoveries")
                        .header("authorization", "Bearer wave2-test-service")
                        .body(Body::from(body.clone()))?,
                ),
            )
        };
        let refused = recover(slow.clone())?.await?;
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
        let committed: i64 = sqlx::query_scalar("SELECT count(*) FROM native_recoveries")
            .fetch_one(&f.db.pool)
            .await?;
        assert_eq!(committed, 0);

        set_clock(&f.db.pool, at).await?;
        assert_eq!(recover(fast.clone())?.await?.status(), StatusCode::OK);
        assert_eq!(recover(fast)?.await?.status(), StatusCode::OK);
        assert_eq!(recover(slow)?.await?.status(), StatusCode::UNAUTHORIZED);
        f.close().await?;
    }
    Ok(())
}

/// The text of every statement sqlx logged. `BEGIN` is not logged.
#[derive(Clone, Default)]
pub(crate) struct StatementLog(pub(crate) Arc<std::sync::Mutex<Vec<String>>>);
#[derive(Default)]
struct StatementText {
    summary: String,
    statement: String,
}
impl tracing::field::Visit for StatementText {
    fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        match field.name() {
            "summary" => value.clone_into(&mut self.summary),
            "db.statement" => value.trim().clone_into(&mut self.statement),
            _ => {}
        }
    }
}
impl tracing_subscriber::Layer<tracing_subscriber::Registry> for StatementLog {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _: tracing_subscriber::layer::Context<'_, tracing_subscriber::Registry>,
    ) {
        if event.metadata().target() != "sqlx::query" {
            return;
        }
        let mut text = StatementText::default();
        event.record(&mut text);
        // sqlx leaves the full text empty when the summary already is the text.
        let sql = if text.statement.is_empty() {
            text.summary
        } else {
            text.statement
        };
        // The pool may open a connection and select the test schema on it.
        if !sql.contains("set_config('search_path'")
            && let Ok(mut log) = self.0.lock()
        {
            log.push(sql);
        }
    }
}
/// Its trust snapshot was refreshed before the admission, as in a busy issuer,
/// so the count does not depend on the snapshot's age.
#[derive(Debug)]
struct WarmSigner(Arc<dyn GrantSigner>);
impl GrantSigner for WarmSigner {
    fn prepare(&self) -> Future<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn sign(&self, payload: &[u8], expires: u64, now: u64) -> Result<String, Error> {
        self.0.sign(payload, expires, now)
    }
    fn resign(&self, input: &str, expires: u64, now: u64) -> Result<String, Error> {
        self.0.resign(input, expires, now)
    }
}
/// Every statement of one successful protocol 2 admission in a World with one
/// channel, in order. Each entry is one round trip while the transaction holds
/// a pool connection and the account lock. Extend it only with a reason, and
/// update `docs/gaps/LOGIN_ROUND_TRIPS.md` with it.
const ADMISSION_STATEMENTS: &[&str] = &[
    "pg_advisory_xact_lock($1)",
    "EXISTS(SELECT 1 FROM native_recoveries WHERE attempt_ref=$1)",
    "pg_advisory_xact_lock($1)",
    "FROM native_admissions WHERE ticket_hash = $1",
    "SELECT account_id FROM game_login_tickets",
    "FROM accounts WHERE id=$1 FOR UPDATE",
    "FROM game_login_tickets WHERE ticket_hash=$1 FOR UPDATE",
    "UPDATE game_login_tickets",
    "pg_advisory_xact_lock($1)",
    "SELECT status FROM accounts",
    "SELECT count(*) FROM native_admissions",
    "FROM account_character_feed WHERE id=1 FOR SHARE",
    "FROM account_character_snapshots",
    "pg_advisory_xact_lock_shared",
    "FROM game_channels WHERE world_id=$1",
    "FROM native_assignment_epoch_locks WHERE id=1 FOR SHARE",
    "FROM native_scope_assignments WHERE world_id=$1 AND channel_id=$2 FOR SHARE",
    "FROM native_runtime_status_reports",
    "FROM game_channels WHERE world_id=$1 AND channel_id=$2 AND native_login_enabled FOR SHARE",
    "FROM game_channels c JOIN native_runtime_status_reports",
    "FROM account_character_feed WHERE id=1 FOR SHARE",
    "FROM game_channels c JOIN native_runtime_status_reports",
    "FROM account_character_feed WHERE id=1 FOR SHARE",
    "SELECT floor(extract(epoch FROM clock_timestamp()) * 1000)",
    "INSERT INTO native_play_generations",
    "UPDATE native_recovery_handles",
    "INSERT INTO native_admissions",
    "SELECT floor(extract(epoch FROM clock_timestamp()) * 1000)",
    "COMMIT",
];
#[tokio::test]
async fn admission_keeps_its_statement_sequence() -> TestResult {
    use tracing::instrument::WithSubscriber;
    use tracing_subscriber::layer::SubscriberExt;
    let mut f = Fixture::new().await?;
    f.signer.prepare().await?;
    f.signer = Arc::new(WarmSigner(f.signer.clone()));
    f.authority.issuance.signer = Some(f.signer.clone());
    let log = StatementLog::default();
    // With one dispatcher alive, a test in another thread can decide for the whole
    // process that nobody reads the statement events. A second one prevents that.
    let _second = tracing::Dispatch::new(tracing_subscriber::registry());
    let result = store::admit(
        &f.db.pool,
        &f.request,
        &Accounts,
        &f.authority,
        Some(f.signer.as_ref()),
        None,
    )
    .with_subscriber(tracing_subscriber::registry().with(log.clone()))
    .await;
    assert!(result.is_ok(), "{result:?}");
    let statements = log.0.lock().map_err(|_| "statement log")?.clone();
    let same = statements.len() == ADMISSION_STATEMENTS.len()
        && statements
            .iter()
            .zip(ADMISSION_STATEMENTS)
            .all(|(sql, part)| sql.contains(part));
    assert!(
        same,
        "expected {} statements, ran {}:\n{}",
        ADMISSION_STATEMENTS.len(),
        statements.len(),
        statements.join("\n")
    );
    f.close().await
}
